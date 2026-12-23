export type ImageDimensions = {
  width: number;
  height: number;
};

const MAX_IMAGE_DIMENSION = 20_000;
const MAX_CACHED_ATTACHMENT_DIMENSIONS = 512;
const POSITIVE_INT_RE = /^[1-9]\d{0,4}$/;
const ATTACHMENT_RAW_PATH_RE = /^\/api\/attachments\/([^/?#]+)\/raw$/i;

const dimensionCache = new Map<string, ImageDimensions>();

function parseValidDimension(value: unknown): number | null {
  if (typeof value === "number") {
    if (!Number.isInteger(value) || value < 1 || value > MAX_IMAGE_DIMENSION) return null;
    return value;
  }
  if (typeof value === "string") {
    const trimmed = value.trim();
    if (!POSITIVE_INT_RE.test(trimmed)) return null;
    const parsed = Number(trimmed);
    if (!Number.isInteger(parsed) || parsed < 1 || parsed > MAX_IMAGE_DIMENSION) return null;
    return parsed;
  }
  return null;
}

export function normalizeImageDimensions(width: unknown, height: unknown): ImageDimensions | null {
  const w = parseValidDimension(width);
  const h = parseValidDimension(height);
  if (w === null || h === null) return null;
  return { width: w, height: h };
}

function attachmentDimensionCacheKey(url: string): string | null {
  const trimmed = String(url ?? "").trim();
  if (!trimmed) return null;
  const lowered = trimmed.toLowerCase();
  if (lowered.startsWith("data:") || lowered.startsWith("blob:") || lowered.startsWith("file:")) {
    return null;
  }
  try {
    const parsed = new URL(trimmed, "http://localhost");
    const match = ATTACHMENT_RAW_PATH_RE.exec(parsed.pathname);
    if (!match?.[1]) return null;
    const workspace = parsed.searchParams.get("workspace")?.trim() ?? "";
    const normalizedPath = parsed.pathname;
    return workspace ? `${normalizedPath}?workspace=${encodeURIComponent(workspace)}` : normalizedPath;
  } catch {
    return null;
  }
}

export function registerAttachmentDimensions(
  url: string,
  dims: { width?: unknown; height?: unknown } | null | undefined,
): void {
  const normalized = normalizeImageDimensions(dims?.width, dims?.height);
  if (!normalized) return;
  const key = attachmentDimensionCacheKey(url);
  if (!key) return;
  if (dimensionCache.has(key)) {
    dimensionCache.delete(key);
  } else if (dimensionCache.size >= MAX_CACHED_ATTACHMENT_DIMENSIONS) {
    const oldest = dimensionCache.keys().next().value;
    if (oldest !== undefined) {
      dimensionCache.delete(oldest);
    }
  }
  dimensionCache.set(key, normalized);
}

export function getCachedAttachmentDimensions(url: string): ImageDimensions | null {
  const key = attachmentDimensionCacheKey(url);
  if (!key) return null;
  const cached = dimensionCache.get(key);
  if (cached) return cached;
  // Fall back to path-only key when workspace query differs or was omitted in a preview URL.
  const queryIdx = key.indexOf("?");
  if (queryIdx > 0) {
    return dimensionCache.get(key.slice(0, queryIdx)) ?? null;
  }
  return null;
}

export function clearAttachmentDimensionCache(): void {
  dimensionCache.clear();
}

export function appendAttachmentDimensionsFragment(
  url: string,
  dims: { width?: unknown; height?: unknown } | null | undefined,
): string {
  const baseUrl = String(url ?? "").trim();
  if (!baseUrl) return baseUrl;
  const normalized = normalizeImageDimensions(dims?.width, dims?.height);
  if (!normalized) return baseUrl;

  const hashIdx = baseUrl.indexOf("#");
  if (hashIdx < 0) {
    return `${baseUrl}#w=${normalized.width}&h=${normalized.height}`;
  }
  const beforeHash = baseUrl.slice(0, hashIdx);
  const rawHash = baseUrl.slice(hashIdx + 1);
  const params = new URLSearchParams(rawHash);
  params.set("w", String(normalized.width));
  params.set("h", String(normalized.height));
  return `${beforeHash}#${params.toString()}`;
}

export function parseAttachmentDimensionsFromUrl(url: string): {
  cleanUrl: string;
  dimensions: ImageDimensions | null;
} {
  const raw = String(url ?? "");
  const hashIdx = raw.indexOf("#");
  if (hashIdx < 0) {
    return { cleanUrl: raw, dimensions: null };
  }
  const beforeHash = raw.slice(0, hashIdx);
  if (!attachmentDimensionCacheKey(beforeHash)) {
    return { cleanUrl: raw, dimensions: null };
  }
  const rawHash = raw.slice(hashIdx + 1);
  if (!rawHash || (!rawHash.includes("w=") && !rawHash.includes("h="))) {
    return { cleanUrl: raw, dimensions: null };
  }
  const params = new URLSearchParams(rawHash);
  const dimensions = normalizeImageDimensions(params.get("w"), params.get("h"));
  if (!dimensions) {
    return { cleanUrl: raw, dimensions: null };
  }
  params.delete("w");
  params.delete("h");
  const remainingHash = params.toString();
  const cleanUrl = remainingHash ? `${beforeHash}#${remainingHash}` : beforeHash;
  return { cleanUrl, dimensions };
}

export function resolveImageDimensions(url: string): {
  cleanUrl: string;
  dimensions: ImageDimensions | null;
} {
  const parsed = parseAttachmentDimensionsFromUrl(url);
  if (parsed.dimensions) {
    registerAttachmentDimensions(parsed.cleanUrl, parsed.dimensions);
    return parsed;
  }
  const cached = getCachedAttachmentDimensions(parsed.cleanUrl);
  return { cleanUrl: parsed.cleanUrl, dimensions: cached };
}
