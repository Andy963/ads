<template>
  <span
    class="hostDefaultIcon"
    role="img"
    aria-label="Host default"
    title="Host default"
    data-testid="host-default-icon"
  >
    <svg
      viewBox="0 0 16 16"
      width="12"
      height="12"
      fill="none"
      stroke="currentColor"
      stroke-width="1.4"
      stroke-linecap="round"
      stroke-linejoin="round"
      aria-hidden="true"
    >
      <rect x="2.25" y="3" width="11.5" height="7.5" rx="1.25" />
      <path d="M1.25 12.75h13.5" />
    </svg>
  </span>
</template>

<style scoped>
.hostDefaultIcon {
  display: inline-flex;
  align-items: center;
  justify-content: center;
  flex: 0 0 auto;
  width: 20px;
  height: 20px;
  border-radius: 6px;
  background: rgba(15, 23, 42, 0.06);
  color: var(--settings-secondary, #64748b);
  vertical-align: middle;
}
</style>
