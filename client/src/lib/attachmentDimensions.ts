export type ImageDimensions = {
  width: number;
  height: number;
};

export type UserMessageImageAttachment = {
  alt: string;
  url: string;
  width?: number;
  height?: number;
};

const MAX_IMAGE_DIMENSION = 20_000;
const MAX_CACHED_ATTACHMENT_DIMENSIONS = 512;
const POSITIVE_INT_RE = /^[1-9]\d{0,4}$/;
const ATTACHMENT_RAW_PATH_RE = /^\/api\/attachments\/([^/?#]+)\/raw$/i;
const SENTINEL_ORIGIN = "http://ads-same-origin.invalid";

function hasAsciiControlChar(value: string): boolean {
  for (let index = 0; index < value.length; index += 1) {
    const code = value.charCodeAt(index);
    if (code <= 0x1f || code === 0x7f) return true;
  }
  return false;
}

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

/**
 * Returns a normalized cache key strictly for canonical same-origin `/api/attachments/<id>/raw`
 * URLs (relative paths starting with a single `/` or absolute URLs matching `window.location.origin`).
 * Cross-origin, protocol-relative (`//...`), and non-root relative (`api/...`) URLs return `null`.
 */
function attachmentDimensionCacheKey(url: string): string | null {
  const trimmed = String(url ?? "").trim();
  if (!trimmed || hasAsciiControlChar(trimmed)) return null;
  const lowered = trimmed.toLowerCase();
  if (lowered.startsWith("data:") || lowered.startsWith("blob:") || lowered.startsWith("file:")) {
    return null;
  }
  if (trimmed.startsWith("//") || trimmed.startsWith("/\\")) {
    return null;
  }
  const isRootRelative = trimmed.startsWith("/");
  let expectedOrigin = SENTINEL_ORIGIN;
  if (!isRootRelative) {
    if (!/^https?:\/\//i.test(trimmed)) {
      return null;
    }
    if (typeof window === "undefined" || !window.location?.origin || window.location.origin === "null") {
      return null;
    }
    expectedOrigin = window.location.origin;
  }
  try {
    const parsed = isRootRelative ? new URL(trimmed, SENTINEL_ORIGIN) : new URL(trimmed);
    if (parsed.origin !== expectedOrigin) {
      return null;
    }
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

/**
 * Looks up cached dimensions scoped to the exact `(pathname, workspace)` attachment key.
 */
export function getCachedAttachmentDimensions(url: string): ImageDimensions | null {
  const key = attachmentDimensionCacheKey(url);
  if (!key) return null;
  return dimensionCache.get(key) ?? null;
}

export function clearAttachmentDimensionCache(): void {
  dimensionCache.clear();
}

export function appendAttachmentDimensionsFragment(
  url: string,
  dims: { width?: unknown; height?: unknown } | null | undefined,
): string {
  const baseUrl = String(url ?? "").trim();
  if (!baseUrl || !attachmentDimensionCacheKey(baseUrl)) return baseUrl;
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

type MarkdownImageSpan = {
  start: number;
  end: number;
  alt: string;
  rawTarget: string;
};

/**
 * Extracts `![alt](target)` image spans using balanced parentheses (matching CommonMark and
 * server-side `ads-state::attachment_store::extract_markdown_image_targets`) so unencoded
 * parentheses in `workspace=...` query strings do not truncate attachment URLs or leak fragments.
 */
function findMarkdownImageSpans(content: string): MarkdownImageSpan[] {
  if (!content || !content.includes("![")) return [];
  const spans: MarkdownImageSpan[] = [];
  let idx = 0;
  while (idx < content.length) {
    const start = content.indexOf("![", idx);
    if (start < 0) break;
    let altEnd = start + 2;
    let foundAltEnd = false;
    while (altEnd < content.length) {
      const ch = content[altEnd]!;
      if (ch === "\\" && altEnd + 1 < content.length) {
        altEnd += 2;
        continue;
      }
      if (ch === "]") {
        foundAltEnd = true;
        break;
      }
      if (ch === "\n") break;
      altEnd += 1;
    }
    if (!foundAltEnd || content[altEnd + 1] !== "(") {
      idx = start + 2;
      continue;
    }
    const targetStart = altEnd + 2;
    let pos = targetStart;
    while (pos < content.length && (content[pos] === " " || content[pos] === "\t")) {
      pos += 1;
    }
    let foundClose = -1;
    if (content[pos] === "<") {
      pos += 1;
      while (pos < content.length) {
        const ch = content[pos]!;
        if (ch === "\\" && pos + 1 < content.length) {
          pos += 2;
          continue;
        }
        if (ch === ">") {
          pos += 1;
          break;
        }
        if (ch === "\n") break;
        pos += 1;
      }
      while (pos < content.length) {
        const ch = content[pos]!;
        if (ch === "\\" && pos + 1 < content.length) {
          pos += 2;
          continue;
        }
        if (ch === ")") {
          foundClose = pos;
          break;
        }
        if (ch === "\n") break;
        pos += 1;
      }
    } else {
      let parenDepth = 0;
      while (pos < content.length) {
        const ch = content[pos]!;
        if (ch === "\\" && pos + 1 < content.length) {
          pos += 2;
          continue;
        }
        if (ch === "(") {
          parenDepth += 1;
          pos += 1;
          continue;
        }
        if (ch === ")") {
          if (parenDepth === 0) {
            foundClose = pos;
            break;
          }
          parenDepth -= 1;
          pos += 1;
          continue;
        }
        if (ch === "\n") break;
        pos += 1;
      }
    }

    if (foundClose >= targetStart) {
      const rawTarget = content.slice(targetStart, foundClose).trim();
      if (rawTarget) {
        spans.push({
          start,
          end: foundClose + 1,
          alt: content.slice(start + 2, altEnd),
          rawTarget,
        });
      }
      idx = foundClose + 1;
    } else {
      idx = start + 2;
    }
  }
  return spans;
}

function unwrapMarkdownImageDestination(rawTarget: string): string {
  const trimmed = rawTarget.trim();
  if (trimmed.startsWith("<")) {
    const close = trimmed.indexOf(">");
    return close > 0 ? trimmed.slice(1, close).trim() : trimmed.slice(1).trim();
  }
  const wsIdx = trimmed.search(/\s/);
  return wsIdx >= 0 ? trimmed.slice(0, wsIdx) : trimmed;
}

export function splitUserMessageImages(content: string): {
  text: string;
  attachments: UserMessageImageAttachment[];
} {
  if (!content) return { text: "", attachments: [] };
  const spans = findMarkdownImageSpans(content);
  if (spans.length === 0) {
    return { text: content.trim(), attachments: [] };
  }
  const attachments: UserMessageImageAttachment[] = [];
  let text = "";
  let cursor = 0;
  for (const span of spans) {
    text += content.slice(cursor, span.start);
    cursor = span.end;
    const destination = unwrapMarkdownImageDestination(span.rawTarget);
    if (!destination) continue;
    const { cleanUrl, dimensions } = resolveImageDimensions(destination);
    if (dimensions) {
      attachments.push({
        alt: span.alt,
        url: cleanUrl,
        width: dimensions.width,
        height: dimensions.height,
      });
    } else {
      attachments.push({ alt: span.alt, url: cleanUrl });
    }
  }
  text += content.slice(cursor);
  return { text: text.trim(), attachments };
}
