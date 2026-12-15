<script setup lang="ts">
import { useId } from "vue";
import type { ModelBrand } from "../lib/modelBrand";

withDefaults(
  defineProps<{
    brand: ModelBrand;
    size?: number;
    monochrome?: boolean;
    fallback?: "send" | "model";
  }>(),
  {
    size: 18,
    monochrome: false,
    fallback: "send",
  },
);

const antigravityGradientId = useId();
const googleGradientId = useId();
</script>

<template>
  <svg
    v-if="brand === 'antigravity'"
    :width="size"
    :height="size"
    viewBox="0 0 24 24"
    aria-hidden="true"
  >
    <defs>
      <linearGradient :id="antigravityGradientId" x1="12%" y1="8%" x2="88%" y2="92%">
        <stop offset="0%" stop-color="#4285f4" />
        <stop offset="55%" stop-color="#6366f1" />
        <stop offset="100%" stop-color="#a855f7" />
      </linearGradient>
    </defs>
    <path
      :fill="monochrome ? 'currentColor' : `url(#${antigravityGradientId})`"
      d="M12 3.2 4.2 19.6a1.1 1.1 0 0 0 1.48 1.45l4.26-2.05a4.9 4.9 0 0 1 4.12 0l4.26 2.05a1.1 1.1 0 0 0 1.48-1.45L12 3.2Zm0 5.35 2.75 6.1a7.1 7.1 0 0 0-5.5 0L12 8.55Z"
    />
  </svg>
  <svg
    v-else-if="brand === 'openai'"
    :width="size"
    :height="size"
    viewBox="0 0 24 24"
    fill="currentColor"
    aria-hidden="true"
  >
    <path d="M22.282 9.821a5.985 5.985 0 0 0-.516-4.91 6.046 6.046 0 0 0-6.51-2.9A6.065 6.065 0 0 0 4.981 4.18a5.985 5.985 0 0 0-3.998 2.9 6.046 6.046 0 0 0 .743 7.097 5.98 5.98 0 0 0 .51 4.911 6.051 6.051 0 0 0 6.515 2.9A5.985 5.985 0 0 0 13.26 24a6.056 6.056 0 0 0 5.772-4.206 5.99 5.99 0 0 0 3.997-2.9 6.056 6.056 0 0 0-.747-7.073zM13.26 22.43a4.476 4.476 0 0 1-2.876-1.04l.141-.081 4.779-2.758a.795.795 0 0 0 .392-.681v-6.737l2.02 1.168a.071.071 0 0 1 .038.052v5.583a4.504 4.504 0 0 1-4.494 4.494zM3.6 18.304a4.47 4.47 0 0 1-.535-3.014l.142.085 4.783 2.759a.771.771 0 0 0 .78 0l5.843-3.369v2.332a.08.08 0 0 1-.033.062L9.74 19.95a4.5 4.5 0 0 1-6.14-1.646zM2.34 7.896a4.485 4.485 0 0 1 2.366-1.973V11.6a.766.766 0 0 0 .388.676l5.815 3.355-2.02 1.168a.076.076 0 0 1-.071 0l-4.83-2.786A4.504 4.504 0 0 1 2.34 7.872zm16.597 3.855-5.833-3.387L15.119 7.2a.076.076 0 0 1 .071 0l4.83 2.791a4.494 4.494 0 0 1-.676 8.105v-5.678a.79.79 0 0 0-.407-.667zm2.01-3.023-.141-.085-4.774-2.782a.776.776 0 0 0-.785 0L9.409 9.23V6.897a.066.066 0 0 1 .028-.061l4.83-2.787a4.5 4.5 0 0 1 6.68 4.66zm-12.64 4.135-2.02-1.164a.08.08 0 0 1-.038-.057V6.075a4.5 4.5 0 0 1 7.375-3.453l-.142.08L8.704 5.46a.795.795 0 0 0-.393.681zm1.097-2.365 2.602-1.5 2.607 1.5v2.999l-2.597 1.5-2.607-1.5Z" />
  </svg>
  <svg
    v-else-if="brand === 'anthropic'"
    :width="size"
    :height="size"
    viewBox="0 0 24 24"
    fill="currentColor"
    aria-hidden="true"
  >
    <path d="M12 2.5a1.1 1.1 0 0 1 1.1 1.1v5.1l3.6-3.6a1.1 1.1 0 1 1 1.56 1.56L14.66 10.26l5.24-.88a1.1 1.1 0 0 1 .36 2.17l-5.24.88 4.42 2.55a1.1 1.1 0 1 1-1.1 1.9l-4.42-2.55 1.8 4.94a1.1 1.1 0 1 1-2.07.75L12 15.16l-1.65 4.86a1.1 1.1 0 1 1-2.07-.75l1.8-4.94-4.42 2.55a1.1 1.1 0 1 1-1.1-1.9l4.42-2.55-5.24-.88a1.1 1.1 0 0 1 .36-2.17l5.24.88-3.6-3.6a1.1 1.1 0 1 1 1.56-1.56l3.6 3.6V3.6A1.1 1.1 0 0 1 12 2.5Z" />
  </svg>
  <svg
    v-else-if="brand === 'google'"
    :width="size"
    :height="size"
    viewBox="0 0 24 24"
    aria-hidden="true"
  >
    <defs>
      <linearGradient :id="googleGradientId" x1="10%" y1="10%" x2="90%" y2="90%">
        <stop offset="0%" stop-color="#4285f4" />
        <stop offset="55%" stop-color="#9b72cb" />
        <stop offset="100%" stop-color="#d96570" />
      </linearGradient>
    </defs>
    <path
      :fill="monochrome ? 'currentColor' : `url(#${googleGradientId})`"
      d="M12 2c.65 5.2 4.8 9.35 10 10-5.2.65-9.35 4.8-10 10-.65-5.2-4.8-9.35-10-10 5.2-.65 9.35-4.8 10-10Z"
    />
  </svg>
  <svg
    v-else-if="brand === 'deepseek'"
    :width="size"
    :height="size"
    viewBox="0 0 24 24"
    fill="currentColor"
    aria-hidden="true"
  >
    <path d="M19.8 8.3c-.6-.3-1.3.1-1.7.6-.5.6-1 1.4-1.5 1.9-.6-.8-1.6-1.8-3.2-2.3-2.5-.8-5.6-.3-7.7 1.4-1.9 1.5-2.8 3.9-2.2 6.1.7 2.5 3.3 4.2 6.4 4.2 3.7 0 6.8-2.2 8-5.1.7-1.6 1.5-3.2 2.3-4.6.4-.8.2-1.8-.4-2.2Zm-10.3 6.2a1.15 1.15 0 1 1 0-2.3 1.15 1.15 0 0 1 0 2.3Z" />
  </svg>
  <svg
    v-else-if="fallback === 'model'"
    :width="size"
    :height="size"
    viewBox="0 0 24 24"
    fill="none"
    stroke="currentColor"
    stroke-width="1.8"
    stroke-linecap="round"
    stroke-linejoin="round"
    aria-hidden="true"
  >
    <rect x="6" y="6" width="12" height="12" rx="2.5" />
    <path d="M9 2v2M15 2v2M9 20v2M15 20v2M2 9h2M2 15h2M20 9h2M20 15h2" />
  </svg>
  <svg
    v-else
    :width="size"
    :height="size"
    viewBox="0 0 20 20"
    fill="currentColor"
    aria-hidden="true"
  >
    <path
      fill-rule="evenodd"
      d="M10 3a.75.75 0 0 1 .53.22l4.5 4.5a.75.75 0 1 1-1.06 1.06l-3.22-3.22V16a.75.75 0 0 1-1.5 0V5.56L6.03 8.78A.75.75 0 1 1 4.97 7.72l4.5-4.5A.75.75 0 0 1 10 3Z"
      clip-rule="evenodd"
    />
  </svg>
</template>
