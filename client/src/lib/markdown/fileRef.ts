export type ParsedFileRef = {
  name: string;
  lineRef: string | null;
  ext: string;
};

const FILE_LINK_RE = /^\[([^\]]*)\]\((file:\/\/[^)\s]+)\)/i;
export const BARE_FILE_URL_GLOBAL_RE = /file:\/\/[^\s<>[\]()]+/gi;
export const TRAILING_PUNCT_RE = /[.,;:!?）」。，、]+$/;
const HASH_LINE_RE = /^#(?:L)?(\d+)(?:-(?:L)?(\d+))?$/i;
const PATH_LINE_SUFFIX_RE = /:(\d+)(?:-(\d+))?(?::\d+)?$/;
const LABEL_LINE_SUFFIX_RE = /(?:\s*[·•]\s*L\d+(?:-L?\d+)?|#L\d+(?:-L?\d+)?|:\d+(?:-\d+)?(?::\d+)?)$/i;

function escapeHtml(text: string): string {
  return text
    .replace(/&/g, "&amp;")
    .replace(/</g, "&lt;")
    .replace(/>/g, "&gt;")
    .replace(/"/g, "&quot;")
    .replace(/'/g, "&#39;");
}

function safeDecodeUri(raw: string): string {
  try {
    return decodeURIComponent(raw);
  } catch {
    return raw;
  }
}

function formatLineRange(start: string, end?: string): string {
  return end && end !== start ? `L${start}-L${end}` : `L${start}`;
}

function extractBasename(rawPath: string): string {
  const normalized = rawPath.replace(/\\/g, "/").replace(/\/+$/, "");
  if (!normalized) return "";
  const idx = normalized.lastIndexOf("/");
  return idx >= 0 ? normalized.slice(idx + 1) : normalized;
}

function extractExtension(filename: string): string {
  const lower = filename.trim().toLowerCase();
  if (!lower) return "";
  if (lower === "dockerfile") return "docker";
  if (lower === "makefile") return "sh";
  const dot = lower.lastIndexOf(".");
  if (dot <= 0 || dot === lower.length - 1) return "";
  return lower.slice(dot + 1);
}

export function parseFileUrlRef(rawUrl: string, rawLabel?: string): ParsedFileRef | null {
  const trimmedUrl = rawUrl.trim();
  if (!/^file:\/\//i.test(trimmedUrl)) return null;

  let rest = trimmedUrl.slice("file://".length);
  let hash = "";
  const hashIdx = rest.indexOf("#");
  if (hashIdx >= 0) {
    hash = rest.slice(hashIdx);
    rest = rest.slice(0, hashIdx);
  }
  const queryIdx = rest.indexOf("?");
  if (queryIdx >= 0) {
    rest = rest.slice(0, queryIdx);
  }

  let lineRef: string | null = null;
  if (hash) {
    const hashMatch = HASH_LINE_RE.exec(hash);
    if (hashMatch?.[1]) {
      lineRef = formatLineRange(hashMatch[1], hashMatch[2]);
    }
  }

  let decodedPath = safeDecodeUri(rest);
  const pathLineMatch = PATH_LINE_SUFFIX_RE.exec(decodedPath);
  if (pathLineMatch?.[1]) {
    if (!lineRef) lineRef = formatLineRange(pathLineMatch[1], pathLineMatch[2]);
    decodedPath = decodedPath.slice(0, pathLineMatch.index);
  }

  const hrefBasename = extractBasename(decodedPath);
  let label = String(rawLabel ?? "").trim();
  if (label.startsWith("`") && label.endsWith("`") && label.length >= 2) {
    label = label.slice(1, -1).trim();
  }

  if (label) {
    const labelLineMatch = LABEL_LINE_SUFFIX_RE.exec(label);
    if (labelLineMatch) {
      if (!lineRef) {
        const nums = labelLineMatch[0].match(/\d+/g);
        if (nums?.[0]) {
          lineRef = formatLineRange(nums[0], nums[1]);
        }
      }
      label = label.slice(0, labelLineMatch.index).trim();
    }
    if (label.includes("/") || label.includes("\\")) {
      label = extractBasename(label);
    }
  }

  const name = label || hrefBasename;
  if (!name) return null;

  const ext = extractExtension(hrefBasename) || extractExtension(name);
  return { name, lineRef, ext };
}

function renderBadgeSvg(bg: string, label: string, fontSize = 7.2): string {
  return (
    `<svg class="md-file-ref-svg" viewBox="0 0 16 16" width="14" height="14" aria-hidden="true">` +
      `<rect x="1" y="1" width="14" height="14" rx="3.5" fill="${bg}" />` +
      `<text x="8" y="10.8" text-anchor="middle" fill="#ffffff" font-family="ui-sans-serif, system-ui, sans-serif" font-size="${fontSize}" font-weight="800">${label}</text>` +
    `</svg>`
  );
}

function renderFileTypeIcon(ext: string): string {
  switch (ext) {
    case "rs":
      return (
        `<svg class="md-file-ref-svg" viewBox="0 0 16 16" width="14" height="14" aria-hidden="true">` +
          `<circle cx="8" cy="8" r="6.5" fill="#c25420" />` +
          `<text x="8" y="10.8" text-anchor="middle" fill="#ffffff" font-family="ui-sans-serif, system-ui, sans-serif" font-size="8.2" font-weight="800">R</text>` +
        `</svg>`
      );
    case "ts":
    case "tsx":
    case "mts":
    case "cts":
      return renderBadgeSvg("#2b74c0", "TS", 6.8);
    case "js":
    case "jsx":
    case "mjs":
    case "cjs":
      return renderBadgeSvg("#ca8a04", "JS", 7);
    case "vue":
      return (
        `<svg class="md-file-ref-svg" viewBox="0 0 16 16" width="14" height="14" aria-hidden="true">` +
          `<path d="M1.5 2.5h3.1L8 8.3l3.4-5.8h3.1L8 13.8 1.5 2.5Z" fill="#2f9e6f" />` +
          `<path d="M4.6 2.5h2.2L8 4.8l1.2-2.3h2.2L8 8.3 4.6 2.5Z" fill="#334155" />` +
        `</svg>`
      );
    case "py":
      return renderBadgeSvg("#3776ab", "PY", 6.8);
    case "go":
      return renderBadgeSvg("#0097a7", "GO", 6.6);
    case "md":
    case "mdx":
      return renderBadgeSvg("#475569", "MD", 6.4);
    case "json":
    case "jsonl":
      return renderBadgeSvg("#b45309", "{}", 7.6);
    case "toml":
    case "yaml":
    case "yml":
    case "ini":
    case "env":
      return (
        `<svg class="md-file-ref-svg" viewBox="0 0 16 16" width="14" height="14" aria-hidden="true">` +
          `<rect x="1" y="1" width="14" height="14" rx="3.5" fill="#64748b" />` +
          `<path d="M4.5 5.5h7M4.5 8h7M4.5 10.5h4.5" stroke="#ffffff" stroke-width="1.4" stroke-linecap="round" />` +
        `</svg>`
      );
    case "css":
    case "scss":
    case "less":
      return renderBadgeSvg("#6366f1", "#", 8.5);
    case "html":
    case "htm":
    case "xml":
    case "svg":
      return renderBadgeSvg("#dc4a24", "&lt;&gt;", 6.6);
    case "sh":
    case "bash":
    case "zsh":
      return renderBadgeSvg("#15803d", "&gt;_", 6.8);
    case "sql":
      return renderBadgeSvg("#0284c7", "DB", 6.6);
    default:
      return (
        `<svg class="md-file-ref-svg" viewBox="0 0 16 16" width="14" height="14" aria-hidden="true">` +
          `<path d="M3.5 2h6l3 3v9a1 1 0 0 1-1 1h-8a1 1 0 0 1-1-1V3a1 1 0 0 1 1-1Z" fill="none" stroke="#64748b" stroke-width="1.35" stroke-linejoin="round" />` +
          `<path d="M9.5 2v3h3" fill="none" stroke="#64748b" stroke-width="1.35" stroke-linejoin="round" />` +
        `</svg>`
      );
  }
}

export function renderFileRefHtml(ref: ParsedFileRef): string {
  const icon = renderFileTypeIcon(ref.ext);
  const nameHtml = `<span class="md-file-ref-name">${escapeHtml(ref.name)}</span>`;
  const lineHtml = ref.lineRef
    ? `<span class="md-file-ref-line"> · ${escapeHtml(ref.lineRef)}</span>`
    : "";
  const extAttr = ref.ext ? ` data-ext="${escapeHtml(ref.ext)}"` : "";
  return `<span class="md-file-ref"${extAttr}><span class="md-file-ref-icon" aria-hidden="true">${icon}</span>${nameHtml}${lineHtml}</span>`;
}

export function matchFileRefAt(src: string, pos: number): { length: number; ref: ParsedFileRef } | null {
  const slice = src.slice(pos);
  if (slice.startsWith("[")) {
    const match = FILE_LINK_RE.exec(slice);
    if (!match) return null;
    const ref = parseFileUrlRef(match[2] ?? "", match[1] ?? "");
    if (!ref) return null;
    return { length: match[0].length, ref };
  }
  return null;
}
