import type { AgyVerificationChallenge } from "../api/types";

const MAX_VERIFICATION_URL_LEN = 16_384;

const ALLOWED_VERIFICATION_HOSTS = new Set([
  "accounts.google.com",
  "support.google.com",
  "myaccount.google.com",
  "developers.google.com",
  "policies.google.com",
]);

function hasControlOrWhitespace(value: string): boolean {
  for (let i = 0; i < value.length; i += 1) {
    const code = value.charCodeAt(i);
    if (code <= 0x20 || code === 0x7f) return true;
  }
  return false;
}

export function isValidAgyVerificationUrl(raw: unknown): raw is string {
  if (typeof raw !== "string") return false;
  const trimmed = raw.trim();
  if (!trimmed || trimmed.length > MAX_VERIFICATION_URL_LEN || hasControlOrWhitespace(trimmed)) {
    return false;
  }
  let parsed: URL;
  try {
    parsed = new URL(trimmed);
  } catch {
    return false;
  }
  if (parsed.protocol !== "https:" || parsed.port !== "" || parsed.username !== "" || parsed.password !== "") {
    return false;
  }
  const host = parsed.hostname.toLowerCase();
  if (!ALLOWED_VERIFICATION_HOSTS.has(host)) {
    return false;
  }
  if (
    host === "accounts.google.com" &&
    (parsed.pathname === "/o/oauth2" ||
      parsed.pathname.startsWith("/o/oauth2/") ||
      parsed.pathname === "/.well-known" ||
      parsed.pathname.startsWith("/.well-known/") ||
      (parsed.pathname === "/" && parsed.search === ""))
  ) {
    return false;
  }
  return true;
}

export function normalizeAgyVerificationChallenge(raw: unknown): AgyVerificationChallenge | null {
  if (!raw || typeof raw !== "object") return null;
  const record = raw as Record<string, unknown>;
  const rawUrl = record.url ?? record.verificationUrl ?? record.validationUrl ?? record.validation_url;
  if (!isValidAgyVerificationUrl(rawUrl)) return null;
  const rawLinkText = record.linkText ?? record.link_text ?? record.verificationLinkText;
  const linkText = typeof rawLinkText === "string" && rawLinkText.trim() ? rawLinkText.trim() : null;
  const rawMessage = record.message;
  const message = typeof rawMessage === "string" && rawMessage.trim() ? rawMessage.trim() : null;
  const rawLearnMore = record.learnMoreUrl ?? record.learn_more_url;
  const learnMoreUrl = isValidAgyVerificationUrl(rawLearnMore) ? rawLearnMore.trim() : null;
  const rawDetectedAt = record.detectedAt ?? record.detected_at;
  const detectedAt = typeof rawDetectedAt === "number" && Number.isFinite(rawDetectedAt) ? rawDetectedAt : null;
  return {
    url: rawUrl.trim(),
    linkText,
    message,
    learnMoreUrl,
    detectedAt,
  };
}

export function detectIosDevice(): boolean {
  return (
    typeof navigator !== "undefined" &&
    (/iPad|iPhone|iPod/.test(navigator.userAgent) ||
      (navigator.platform === "MacIntel" && navigator.maxTouchPoints > 1))
  );
}

export function openExternalAuthUrl(
  event: MouseEvent,
  url: string,
  isIosDevice: boolean = detectIosDevice(),
): void {
  if (
    !url ||
    isIosDevice ||
    event.button !== 0 ||
    event.metaKey ||
    event.ctrlKey ||
    event.shiftKey ||
    event.altKey
  ) {
    return;
  }
  if (typeof window.open === "function") {
    const popup = window.open("", "_blank", "popup=yes,width=540,height=720");
    if (popup) {
      event.preventDefault();
      try {
        popup.opener = null;
      } catch {
        // Ignore read-only opener in restricted environments.
      }
      if (typeof popup.location?.replace === "function") {
        popup.location.replace(url);
      } else if (popup.location) {
        popup.location.href = url;
      }
      popup.focus?.();
    }
  }
}
