<script setup lang="ts">
import { onBeforeUnmount, ref, watch } from "vue";
import { loadMarkdown, loadedMarkdown } from "../lib/markdown/loader";
import { copyTextToClipboard } from "../lib/clipboard";

const props = withDefaults(
  defineProps<{
    content: string;
    tone?: "default" | "inverted";
  }>(),
  {
    tone: "default",
  },
);

let lastCodeCopyButton: HTMLButtonElement | null = null;
let lastCodeCopyTimer: ReturnType<typeof setTimeout> | null = null;

function resetCodeCopyToast(): void {
  if (lastCodeCopyTimer) {
    clearTimeout(lastCodeCopyTimer);
    lastCodeCopyTimer = null;
  }
  if (lastCodeCopyButton) {
    lastCodeCopyButton.setAttribute("data-state", "idle");
    lastCodeCopyButton = null;
  }
}

onBeforeUnmount(() => {
  resetCodeCopyToast();
});

async function onClick(ev: MouseEvent): Promise<void> {
  const target = ev.target as HTMLElement | null;
  if (!target) return;

  const toggle = target.closest("button.md-code-toggle") as HTMLButtonElement | null;
  if (toggle) {
    const wrapper = toggle.closest(".md-codeblock");
    if (!wrapper) return;
    const expanded = wrapper.getAttribute("data-expanded") === "true";
    const nextExpanded = !expanded;
    wrapper.setAttribute("data-expanded", String(nextExpanded));
    wrapper.classList.toggle("md-codeblock--clamped", !nextExpanded);
    wrapper.classList.toggle("md-codeblock--expanded", nextExpanded);
    toggle.setAttribute("aria-expanded", String(nextExpanded));
    toggle.setAttribute("aria-label", nextExpanded ? "Collapse code" : "Show full code");
    toggle.textContent = nextExpanded ? "Collapse" : "Show full code";
    return;
  }

  const btn = target.closest("button.md-codecopy") as HTMLButtonElement | null;
  if (btn) {
    const wrapper = btn.closest(".md-codeblock");
    const codeEl = wrapper?.querySelector("pre code") as HTMLElement | null;
    const codeText = codeEl?.textContent ?? "";
    if (!codeText.trim()) return;

    const ok = await copyTextToClipboard(codeText);
    if (!ok) return;

    resetCodeCopyToast();
    btn.setAttribute("data-state", "copied");
    lastCodeCopyButton = btn;
    lastCodeCopyTimer = setTimeout(() => {
      resetCodeCopyToast();
    }, 1400);
    return;
  }

  const anchor = target.closest("a") as HTMLAnchorElement | null;
  if (!anchor) return;

  const href = String(anchor.getAttribute("href") ?? "").trim();
  if (/^https?:\/\//i.test(href)) {
    // Defense-in-depth: never let an external markdown link hijack the SPA host
    // window (standalone PWA windows have no navigation chrome to go back).
    if (ev.defaultPrevented) return;
    if (ev.button !== 0 || ev.metaKey || ev.ctrlKey || ev.shiftKey || ev.altKey) return;
    ev.preventDefault();
    window.open(href, "_blank", "noopener,noreferrer");
  } else if (!href.startsWith("#")) {
    // Local file links, relative links, or unknown protocols must not unload the SPA window
    ev.preventDefault();
  }
}

// The markdown pipeline loads as an async chunk; until it arrives the source
// renders as plain text so messages stay readable, then swap to full HTML.
const html = ref("");
const pipelineReady = ref(Boolean(loadedMarkdown()));

watch(
  () => props.content,
  (content) => {
    const mod = loadedMarkdown();
    if (mod) {
      html.value = mod.renderMarkdownToHtml(content);
      return;
    }
    void loadMarkdown().then((loaded) => {
      pipelineReady.value = true;
      html.value = loaded.renderMarkdownToHtml(props.content);
    });
  },
  { immediate: true },
);
</script>

<template>
  <div v-if="pipelineReady" class="md" :class="{ inverted: tone === 'inverted' }" v-html="html" @click="onClick" />
  <div v-else class="md mdPending" :class="{ inverted: tone === 'inverted' }">{{ content }}</div>
</template>

<style scoped>
.md {
  font-family: var(--font-sans);
  font-size: 16px;
  line-height: 1.6;
  color: var(--github-text);
  white-space: normal;
  word-break: break-word;
  overflow-wrap: anywhere;
}

.mdPending {
  white-space: pre-wrap;
}

.md.inverted {
  color: rgba(255, 255, 255, 0.95);
}

.md :deep(p) {
  margin: 0;
}

.md :deep(p + p) {
  margin-top: 8px;
}

.md :deep(h1),
.md :deep(h2),
.md :deep(h3),
.md :deep(h4),
.md :deep(h5),
.md :deep(h6) {
  margin: 10px 0 6px 0;
  font-weight: 800;
  line-height: 1.35;
  color: inherit;
}

/*
  Markdown headings default to very large browser styles (e.g. h1 ~2em).
  All headings share the 16px chat baseline; hierarchy is carried by weight
  and spacing so pasted prompts never blow up the layout.
*/
.md :deep(h1) {
  font-size: 16px;
  font-weight: 800;
  margin: 12px 0 8px 0;
}

.md :deep(h2) {
  font-size: 16px;
  font-weight: 700;
  margin: 10px 0 6px 0;
}

.md :deep(h3),
.md :deep(h4),
.md :deep(h5),
.md :deep(h6) {
  font-size: 16px;
  font-weight: 600;
  margin: 8px 0 4px 0;
}

.md :deep(ul),
.md :deep(ol) {
  margin: 6px 0 6px 18px;
  padding: 0;
}

.md :deep(li) {
  margin: 3px 0;
}

.md :deep(a) {
  color: var(--github-accent);
  text-decoration: underline;
  text-underline-offset: 2px;
}

.md.inverted :deep(a) {
  color: rgba(255, 255, 255, 0.95);
}

.md :deep(code) {
  font-family: var(--font-mono);
  font-size: 14px;
}

.md :deep(:not(pre) > code) {
  padding: 2px 6px;
  border-radius: 6px;
  background: var(--md-inline-code-bg);
  border: 1px solid var(--md-inline-code-border);
  color: var(--md-inline-code-fg);
}

.md :deep(.md-diffstat) {
  font-family: var(--font-mono);
  font-size: 14px;
  white-space: nowrap;
}

.md :deep(.md-file-ref) {
  display: inline-flex;
  align-items: center;
  gap: 4px;
  vertical-align: -2px;
  max-width: 100%;
  font-family: var(--font-sans);
  font-size: 14.5px;
  font-weight: 500;
  line-height: 1.35;
  color: var(--file-ref-color);
  cursor: default;
}

.md :deep(.md-file-ref-icon) {
  display: inline-flex;
  align-items: center;
  justify-content: center;
  flex: 0 0 auto;
}

.md :deep(.md-file-ref-svg) {
  display: block;
}

.md :deep(.md-file-ref-name) {
  overflow-wrap: anywhere;
}

.md :deep(.md-file-ref-line) {
  color: var(--file-ref-color);
  white-space: nowrap;
}

.md.inverted :deep(.md-file-ref),
.md.inverted :deep(.md-file-ref-line) {
  color: #a5f3fc;
}

.md :deep(.md-diffstat-add) {
  color: var(--success);
  font-weight: 700;
}

.md :deep(.md-diffstat-del) {
  color: var(--danger);
  font-weight: 700;
}

.md.inverted :deep(.md-diffstat-add) {
  color: #4ade80;
}

.md.inverted :deep(.md-diffstat-del) {
  color: #f87171;
}

.md.inverted :deep(:not(pre) > code) {
  background: rgba(255, 255, 255, 0.14);
  border-color: rgba(255, 255, 255, 0.22);
}

.md :deep(.md-codeblock) {
  position: relative;
  margin: 8px 0;
  border: 1px solid var(--github-border);
  border-radius: 12px;
  background: var(--github-code-bg);
  overflow: hidden;
  box-shadow: inset 0 1px 0 var(--md-codeblock-inset);
}

.md :deep(details.md-codeblock) {
  padding: 0;
}

.md :deep(details.md-codeblock > summary) {
  list-style: none;
  cursor: pointer;
  user-select: none;
  border-radius: 0;
  border: none;
  border-bottom: 1px solid var(--github-border);
  background: var(--github-code-header);
  padding: 10px 12px;
  font-family: var(--font-mono);
  font-size: 14px;
  line-height: 1.45;
  color: var(--github-muted);
  display: flex;
  align-items: baseline;
  gap: 10px;
}

.md :deep(details.md-codeblock[data-kind="patch"]) {
  margin: 6px 0;
}

.md :deep(details.md-codeblock[data-kind="patch"] > summary) {
  padding: 6px 10px;
  line-height: 1.35;
  align-items: center;
  gap: 8px;
}

.md :deep(details.md-codeblock > summary::-webkit-details-marker) {
  display: none;
}

.md :deep(details.md-codeblock > summary .md-collapsible-title) {
  font-weight: 800;
  color: var(--github-text);
  flex: 0 0 auto;
}

.md :deep(details.md-codeblock > summary .md-collapsible-files) {
  min-width: 0;
  flex: 1 1 auto;
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
  opacity: 0.9;
}

.md :deep(details.md-codeblock > summary .md-collapsible-hint) {
  flex: 0 0 auto;
  opacity: 0.7;
  font-weight: 700;
  letter-spacing: 0.01em;
}

.md :deep(details.md-codeblock > summary .md-collapsible-hint::before) {
  content: attr(data-closed);
}

.md :deep(details.md-codeblock[open] > summary .md-collapsible-hint::before) {
  content: attr(data-open);
}

.md :deep(details.md-codeblock[open] > summary) {
  border-bottom-left-radius: 0;
  border-bottom-right-radius: 0;
}

.md :deep(.md-codeblock pre) {
  margin: 0;
  padding: 14px 16px;
  border-radius: 0;
  border: none;
  background: transparent;
  overflow-x: auto;
  overflow-y: auto;
  max-height: 400px;
  scrollbar-gutter: stable;
  scrollbar-width: thin;
  scrollbar-color: var(--scrollbar-thumb) transparent;
}

.md :deep(.md-codeblock--clamped .md-codeblock-body) {
  position: relative;
}

.md :deep(.md-codeblock--clamped .md-codeblock-body::after) {
  position: absolute;
  right: 0;
  bottom: 0;
  left: 0;
  height: 56px;
  content: "";
  background: linear-gradient(to bottom, transparent, var(--github-code-bg));
  pointer-events: none;
}

.md :deep(.md-codeblock--clamped .md-codeblock-body pre) {
  overflow-y: hidden;
}

.md :deep(.md-codeblock--expanded .md-codeblock-body pre) {
  max-height: none;
}

.md :deep(.md-code-toggle) {
  display: block;
  width: 100%;
  padding: 7px 12px;
  border: 0;
  border-top: 1px solid var(--github-border);
  background: var(--github-code-header);
  color: var(--github-muted);
  cursor: pointer;
  font-size: 12px;
  font-weight: 700;
  text-align: center;
}

.md :deep(.md-code-toggle:hover) {
  color: var(--github-text);
}

.md :deep(.md-code-toggle:focus-visible) {
  outline: 2px solid var(--focus-ring);
  outline-offset: -2px;
}

.md :deep(.md-codeblock pre)::-webkit-scrollbar {
  width: 6px;
  height: 6px;
}

.md :deep(.md-codeblock pre)::-webkit-scrollbar-thumb {
  background: var(--scrollbar-thumb);
  border-radius: 999px;
}

.md :deep(.md-codeblock pre)::-webkit-scrollbar-track {
  background: transparent;
}

.md :deep(details.md-codeblock[data-kind="patch"] .md-codeblock-body pre) {
  padding: 8px 10px;
}

.md :deep(details.md-codeblock[open] .md-codeblock-body pre) {
  border-top-left-radius: 0;
  border-top-right-radius: 0;
}

.md.inverted :deep(.md-codeblock pre) {
  border-color: rgba(255, 255, 255, 0.22);
  background: rgba(255, 255, 255, 0.12);
}

.md :deep(.md-codecopy) {
  position: absolute;
  top: 10px;
  right: 10px;
  width: 28px;
  height: 28px;
  padding: 0;
  border-radius: 8px;
  border: 1px solid var(--github-border);
  background: var(--md-codecopy-bg);
  color: var(--github-muted);
  font-size: 12px;
  cursor: pointer;
  opacity: 0.75;
  transition:
    opacity 120ms ease,
    background 120ms ease,
    color 120ms ease,
    border-color 120ms ease,
    outline-color 120ms ease;
  display: grid;
  place-items: center;
}

.md :deep(.md-codecopy:hover) {
  opacity: 1;
  background: var(--md-codecopy-bg-hover);
  border-color: var(--github-border);
  color: var(--github-text);
}

.md :deep(.md-codecopy:active),
.md :deep(.md-codecopy:focus),
.md :deep(.md-codecopy:focus-visible) {
  background: var(--md-codecopy-bg-hover);
  border-color: var(--github-accent);
  color: var(--github-text);
}

.md :deep(.md-codecopy:focus-visible) {
  outline: 2px solid var(--focus-ring);
  outline-offset: 2px;
}

.md.inverted :deep(.md-codecopy) {
  background: transparent;
  border-color: rgba(255, 255, 255, 0.26);
  color: rgba(255, 255, 255, 0.82);
}

.md.inverted :deep(.md-codecopy:hover) {
  background: transparent;
  border-color: rgba(255, 255, 255, 0.38);
  color: rgba(255, 255, 255, 0.95);
}

.md.inverted :deep(.md-codecopy:active),
.md.inverted :deep(.md-codecopy:focus),
.md.inverted :deep(.md-codecopy:focus-visible) {
  background: transparent;
  border-color: rgba(255, 255, 255, 0.46);
  color: rgba(255, 255, 255, 0.98);
}

.md :deep(.md-codecopy .md-icon.check) {
  display: none;
}

.md :deep(.md-codecopy[data-state="copied"] .md-icon.copy) {
  display: none;
}

.md :deep(.md-codecopy[data-state="copied"] .md-icon.check) {
  display: block;
}

.md :deep(.md-codeblock:hover .md-codecopy) {
  opacity: 1;
}

.md :deep(.hljs) {
  background: transparent;
  color: var(--github-text);
}

.md.inverted :deep(.hljs) {
  color: rgba(255, 255, 255, 0.95);
}

.md :deep(.hljs-keyword),
.md :deep(.hljs-selector-tag),
.md :deep(.hljs-literal),
.md :deep(.hljs-subst) {
  color: var(--hljs-keyword);
}

.md :deep(.hljs-string),
.md :deep(.hljs-title),
.md :deep(.hljs-section),
.md :deep(.hljs-doctag),
.md :deep(.hljs-regexp) {
  color: var(--hljs-string);
}

.md :deep(.hljs-comment),
.md :deep(.hljs-quote) {
  color: var(--hljs-comment);
  font-style: italic;
}

.md.inverted :deep(.hljs-comment) {
  color: rgba(226, 232, 240, 0.7);
}

.md :deep(.hljs-number) {
  color: var(--hljs-number);
}

.md :deep(.hljs-attr),
.md :deep(.hljs-attribute),
.md :deep(.hljs-property),
.md :deep(.hljs-variable),
.md :deep(.hljs-template-variable),
.md :deep(.hljs-link),
.md :deep(.hljs-symbol) {
  color: var(--hljs-attr);
}

.md :deep(.hljs-built_in),
.md :deep(.hljs-type),
.md :deep(.hljs-class .hljs-title),
.md :deep(.hljs-function .hljs-title),
.md :deep(.hljs-selector-id),
.md :deep(.hljs-selector-class) {
  color: var(--hljs-builtin);
}

.md :deep(.hljs-addition) {
  color: var(--hljs-addition-fg);
  background: var(--hljs-addition-bg);
}

.md :deep(.hljs-deletion) {
  color: var(--hljs-deletion-fg);
  background: var(--hljs-deletion-bg);
}

.md :deep(.hljs-meta) {
  color: var(--hljs-meta);
}

.md.inverted :deep(.hljs-addition) {
  color: rgba(134, 239, 172, 0.95);
}

.md.inverted :deep(.hljs-deletion) {
  color: rgba(252, 165, 165, 0.95);
}

.md.inverted :deep(.hljs-meta) {
  color: rgba(226, 232, 240, 0.9);
}

.md :deep(img) {
  --md-img-max-w: 25%;
  --md-img-max-h: 20vh;
  display: block;
  max-width: var(--md-img-max-w);
  height: auto;
  max-height: var(--md-img-max-h);
  object-fit: contain;
}

.md :deep(blockquote) {
  margin: 10px 0;
  padding: 0 0 0 12px;
  border-left: 4px solid var(--github-border-muted);
  color: var(--github-muted);
}

.md :deep(hr) {
  margin: 14px 0;
  border: 0;
  border-top: 1px solid var(--github-border-muted);
}

.md :deep(table) {
  width: 100%;
  margin: 10px 0;
  border-collapse: collapse;
  border-spacing: 0;
  display: block;
  overflow-x: auto;
}

.md :deep(th),
.md :deep(td) {
  padding: 6px 12px;
  border: 1px solid var(--github-border-muted);
  text-align: left;
}

.md :deep(th) {
  background: var(--github-code-header);
  font-weight: 700;
}

.md :deep(tr:nth-child(2n) td) {
  background: var(--github-table-stripe);
}

.md :deep(strong) {
  color: inherit;
}

@media (max-width: 480px) {
  .md :deep(img) {
    --md-img-max-w: 50%;
  }
}
</style>
