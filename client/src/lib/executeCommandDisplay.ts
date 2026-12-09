export type DistilledExecuteCommand = {
  verb: string;
  target: string;
  raw: string;
};

const WRAPPER_SHELLS = new Set(["bash", "sh", "zsh"]);
const PREAMBLE_COMMANDS = new Set(["cd", "set", "export", "umask", "source", "."]);
const ENV_ASSIGNMENT_RE = /^[A-Za-z_][A-Za-z0-9_]*=/;
const EXIT_CODE_RE = /\[exit code (-?\d+)\]/g;
const DEEP_ABS_PATH_PREFIX_RE = /^\/(?:home|Users|tmp|var|opt|etc|usr|private)\//;

export function parseShellWords(command: string): string[] | null {
  const words: string[] = [];
  let word = "";
  let quote: "'" | '"' | null = null;
  let started = false;

  for (let index = 0; index < command.length; index += 1) {
    const character = command[index] ?? "";

    if (quote === "'") {
      if (character === "'") quote = null;
      else word += character;
      continue;
    }

    if (quote === '"') {
      if (character === '"') {
        quote = null;
      } else if (character === "\\") {
        const next = command[index + 1];
        if (next === "\n") {
          index += 1;
        } else if (next && ['"', "\\", "$", "`"].includes(next)) {
          word += next;
          index += 1;
        } else {
          word += character;
        }
      } else {
        word += character;
      }
      continue;
    }

    if (character === "\\") {
      const next = command[index + 1];
      if (!next) return null;
      if (next !== "\n") word += next;
      started = true;
      index += 1;
    } else if (character === "'" || character === '"') {
      quote = character;
      started = true;
    } else if (/\s/.test(character)) {
      if (started) {
        words.push(word);
        word = "";
        started = false;
      }
    } else {
      word += character;
      started = true;
    }
  }

  if (quote) return null;
  if (started) words.push(word);
  return words;
}

export function unwrapExecuteCommand(command: unknown): string {
  const rawCommand = String(command ?? "");
  const words = parseShellWords(rawCommand);
  if (!words || words.length !== 3) return rawCommand;

  const executable = words[0]?.split("/").at(-1);
  if (!executable || !WRAPPER_SHELLS.has(executable) || !["-lc", "-c"].includes(words[1] ?? "")) {
    return rawCommand;
  }
  return words[2] ?? rawCommand;
}

export function extractExecuteExitCode(content: unknown): number | null {
  const text = String(content ?? "");
  if (!text) return null;
  let lastCode: number | null = null;
  EXIT_CODE_RE.lastIndex = 0;
  let match: RegExpExecArray | null;
  while ((match = EXIT_CODE_RE.exec(text)) !== null) {
    const parsed = Number(match[1]);
    if (Number.isFinite(parsed) && parsed !== 0) {
      lastCode = Math.trunc(parsed);
    }
  }
  return lastCode;
}

function splitTopLevelSegments(script: string): string[] {
  const segments: string[] = [];
  let current = "";
  let quote: "'" | '"' | null = null;
  let parenDepth = 0;

  const pushCurrent = () => {
    const trimmed = current.trim();
    if (trimmed) segments.push(trimmed);
    current = "";
  };

  for (let i = 0; i < script.length; i += 1) {
    const ch = script[i] ?? "";
    const next = script[i + 1] ?? "";

    if (quote === "'") {
      current += ch;
      if (ch === "'") quote = null;
      continue;
    }
    if (quote === '"') {
      current += ch;
      if (ch === "\\" && i + 1 < script.length) {
        current += next;
        i += 1;
      } else if (ch === '"') {
        quote = null;
      }
      continue;
    }

    if (ch === "\\" && i + 1 < script.length) {
      current += ch + next;
      i += 1;
      continue;
    }
    if (ch === "'" || ch === '"') {
      quote = ch;
      current += ch;
      continue;
    }
    if (ch === "(") {
      parenDepth += 1;
      current += ch;
      continue;
    }
    if (ch === ")" && parenDepth > 0) {
      parenDepth -= 1;
      current += ch;
      continue;
    }
    if (parenDepth === 0) {
      if (ch === "\n" || ch === ";") {
        pushCurrent();
        continue;
      }
      if ((ch === "&" && next === "&") || (ch === "|" && next === "|")) {
        pushCurrent();
        i += 1;
        continue;
      }
    }
    current += ch;
  }

  pushCurrent();
  return segments;
}

function stripPipelineAndRedirections(segment: string): string {
  let out = "";
  let quote: "'" | '"' | null = null;
  let parenDepth = 0;

  for (let i = 0; i < segment.length; i += 1) {
    const ch = segment[i] ?? "";
    const next = segment[i + 1] ?? "";

    if (quote === "'") {
      out += ch;
      if (ch === "'") quote = null;
      continue;
    }
    if (quote === '"') {
      out += ch;
      if (ch === "\\" && i + 1 < segment.length) {
        out += next;
        i += 1;
      } else if (ch === '"') {
        quote = null;
      }
      continue;
    }

    if (ch === "\\" && i + 1 < segment.length) {
      out += ch + next;
      i += 1;
      continue;
    }
    if (ch === "'" || ch === '"') {
      quote = ch;
      out += ch;
      continue;
    }
    if (ch === "(") {
      parenDepth += 1;
      out += ch;
      continue;
    }
    if (ch === ")" && parenDepth > 0) {
      parenDepth -= 1;
      out += ch;
      continue;
    }
    if (parenDepth === 0) {
      if (ch === "|") break;
      if (ch === ">" || ch === "<") break;
      if (/\d/.test(ch) && (next === ">" || next === "<") && (i === 0 || /\s/.test(segment[i - 1] ?? ""))) {
        break;
      }
    }
    out += ch;
  }

  return out.trim();
}

function tokenizeSegment(segment: string): string[] {
  const cleaned = stripPipelineAndRedirections(segment);
  const parsed = parseShellWords(cleaned);
  if (parsed && parsed.length > 0) return parsed;
  return cleaned.split(/\s+/).filter(Boolean);
}

function stripLeadingEnvAssignments(tokens: string[]): string[] {
  let idx = 0;
  while (idx < tokens.length && ENV_ASSIGNMENT_RE.test(tokens[idx] ?? "")) {
    idx += 1;
  }
  return idx < tokens.length ? tokens.slice(idx) : tokens;
}

function truncateToken(value: string, maxChars = 34): string {
  const trimmed = value.trim();
  if (trimmed.length <= maxChars) return trimmed;
  return `${trimmed.slice(0, maxChars - 1)}…`;
}

function compactPathToken(raw: string): string {
  const cleaned = raw.trim().replace(/\/+$/, "");
  if (!cleaned) return "";
  if (cleaned === "/" || cleaned === "." || cleaned === "..") return cleaned;
  if (cleaned.includes("/") && (DEEP_ABS_PATH_PREFIX_RE.test(cleaned) || cleaned.length > 28)) {
    const parts = cleaned.split("/").filter(Boolean);
    if (parts.length >= 2) {
      const parent = parts[parts.length - 2]!;
      const base = parts[parts.length - 1]!;
      const twoSeg = `${parent}/${base}`;
      return twoSeg.length <= 34 ? twoSeg : truncateToken(base);
    }
    return truncateToken(parts[parts.length - 1] ?? cleaned);
  }
  return truncateToken(cleaned);
}

function normalizeExecutableName(raw: string): string {
  const trimmed = raw.trim();
  if (!trimmed) return "";
  if (trimmed.startsWith("./") || trimmed.startsWith("../")) {
    return compactPathToken(trimmed);
  }
  if (trimmed.startsWith("/")) {
    return trimmed.split("/").at(-1) ?? trimmed;
  }
  return trimmed;
}

function joinTargets(parts: string[], maxItems = 2): string {
  const unique: string[] = [];
  for (const part of parts) {
    const normalized = part.trim();
    if (!normalized || unique.includes(normalized)) continue;
    unique.push(normalized);
    if (unique.length >= maxItems) break;
  }
  return unique.join(" · ");
}

function distillCargo(args: string[]): { verb: string; target: string } {
  const sub = args[0] && !args[0].startsWith("-") ? args[0] : "";
  const rest = sub ? args.slice(1) : args;
  const verb = sub ? `cargo ${sub}` : "cargo";
  const targets: string[] = [];
  const skipValueFlags = new Set([
    "--manifest-path",
    "--target-dir",
    "--target",
    "--color",
    "--message-format",
    "--jobs",
    "-j",
    "--features",
    "--profile",
  ]);
  const captureValueFlags = new Set(["-p", "--package", "--test", "--bin", "--example"]);

  let afterDoubleDash = false;
  for (let i = 0; i < rest.length; i += 1) {
    const tok = rest[i] ?? "";
    if (tok === "--") {
      afterDoubleDash = true;
      continue;
    }
    if (afterDoubleDash) {
      if (!tok.startsWith("-")) targets.push(truncateToken(tok, 28));
      continue;
    }
    if (captureValueFlags.has(tok)) {
      const val = rest[i + 1];
      if (val) targets.push(truncateToken(val, 28));
      i += 1;
      continue;
    }
    if (skipValueFlags.has(tok)) {
      i += 1;
      continue;
    }
    if (tok === "--release") {
      targets.push("release");
      continue;
    }
    if (tok === "--workspace") {
      targets.push("workspace");
      continue;
    }
    if (tok.startsWith("--package=")) {
      targets.push(truncateToken(tok.slice("--package=".length), 28));
      continue;
    }
    if (tok.startsWith("--test=")) {
      targets.push(truncateToken(tok.slice("--test=".length), 28));
      continue;
    }
    if (tok.startsWith("-")) continue;
    targets.push(compactPathToken(tok));
  }

  return { verb, target: joinTargets(targets, 3) };
}

function distillPackageManager(execName: string, args: string[]): { verb: string; target: string } {
  let workspaceDir = "";
  const remaining: string[] = [];
  const valueFlags = new Set(["--prefix", "-C", "--dir", "--cwd", "--filter"]);

  for (let i = 0; i < args.length; i += 1) {
    const tok = args[i] ?? "";
    if (tok === "--") {
      remaining.push(...args.slice(i + 1));
      break;
    }
    if (valueFlags.has(tok)) {
      const val = args[i + 1];
      if (val) workspaceDir = compactPathToken(val);
      i += 1;
      continue;
    }
    if (tok.startsWith("--prefix=")) {
      workspaceDir = compactPathToken(tok.slice("--prefix=".length));
      continue;
    }
    if (tok.startsWith("-")) continue;
    remaining.push(tok);
  }

  let sub = remaining[0] ?? "";
  let tail = remaining.slice(1);
  if (sub === "run" && tail[0]) {
    sub = tail[0];
    tail = tail.slice(1);
  }

  const verb = sub ? `${execName} ${sub}` : execName;
  const targets: string[] = [];
  if (workspaceDir) targets.push(workspaceDir);
  for (const tok of tail) {
    if (tok.startsWith("-")) continue;
    targets.push(compactPathToken(tok));
  }
  return { verb, target: joinTargets(targets, 2) };
}

function distillGit(args: string[]): { verb: string; target: string } {
  const skipGlobalValueFlags = new Set(["-C", "-c", "--git-dir", "--work-tree"]);
  let idx = 0;
  while (idx < args.length) {
    const tok = args[idx] ?? "";
    if (skipGlobalValueFlags.has(tok)) {
      idx += 2;
      continue;
    }
    if (tok.startsWith("-")) {
      idx += 1;
      continue;
    }
    break;
  }

  const sub = args[idx] ?? "";
  const rest = sub ? args.slice(idx + 1) : [];
  const verb = sub ? `git ${sub}` : "git";
  const skipValueFlags = new Set(["-n", "-m", "--message", "--format", "--pretty", "-u"]);
  const targets: string[] = [];

  for (let i = 0; i < rest.length; i += 1) {
    const tok = rest[i] ?? "";
    if (tok === "--") continue;
    if (tok === "-b" || tok === "-B") {
      const branch = rest[i + 1];
      if (branch) targets.push(truncateToken(branch, 28));
      i += 1;
      continue;
    }
    if (skipValueFlags.has(tok)) {
      i += 1;
      continue;
    }
    if (tok.startsWith("-")) continue;
    targets.push(compactPathToken(tok));
  }

  return { verb, target: joinTargets(targets, 2) };
}

function distillGh(args: string[]): { verb: string; target: string } {
  const noun = args[0] && !args[0].startsWith("-") ? args[0] : "";
  const action = noun && args[1] && !args[1].startsWith("-") ? args[1] : "";
  const start = action ? 2 : noun ? 1 : 0;
  const verb = action ? `gh ${noun} ${action}` : noun ? `gh ${noun}` : "gh";
  const skipValueFlags = new Set([
    "--title",
    "--body",
    "--body-file",
    "--comment",
    "--json",
    "--jq",
    "--template",
    "--limit",
    "--state",
    "--reason",
    "--head",
    "--repo",
    "-R",
    "-t",
    "-b",
  ]);
  const targets: string[] = [];
  let baseBranch = "";

  for (let i = start; i < args.length; i += 1) {
    const tok = args[i] ?? "";
    if (tok === "--base" || tok === "-B") {
      baseBranch = args[i + 1] ?? "";
      i += 1;
      continue;
    }
    if (skipValueFlags.has(tok)) {
      i += 1;
      continue;
    }
    if (tok.startsWith("-")) continue;
    targets.push(/^\d+$/.test(tok) ? `#${tok}` : compactPathToken(tok));
  }
  if (targets.length === 0 && baseBranch) {
    targets.push(truncateToken(baseBranch, 24));
  }

  return { verb, target: joinTargets(targets, 2) };
}

function distillSearch(execName: string, args: string[]): { verb: string; target: string } {
  const skipValueFlags = new Set([
    "-A",
    "-B",
    "-C",
    "-m",
    "-f",
    "-g",
    "--glob",
    "-t",
    "--type",
    "--max-count",
    "--exclude",
    "--exclude-dir",
    "--include",
  ]);
  let pattern = "";
  const paths: string[] = [];

  for (let i = 0; i < args.length; i += 1) {
    const tok = args[i] ?? "";
    if (tok === "--") {
      for (const tail of args.slice(i + 1)) {
        if (!pattern) pattern = truncateToken(tail, 24);
        else paths.push(compactPathToken(tail));
      }
      break;
    }
    if (tok === "-e" || tok === "--regexp") {
      const val = args[i + 1];
      if (val && !pattern) pattern = truncateToken(val, 24);
      i += 1;
      continue;
    }
    if (skipValueFlags.has(tok)) {
      i += 1;
      continue;
    }
    if (tok.startsWith("-")) continue;
    if (!pattern) pattern = truncateToken(tok, 24);
    else paths.push(compactPathToken(tok));
  }

  const parts = [pattern, ...paths.slice(0, 1)].filter(Boolean);
  return { verb: execName, target: joinTargets(parts, 2) };
}

function distillSubcommandTool(execName: string, args: string[]): { verb: string; target: string } {
  const skipValueFlags = new Set([
    "--unit",
    "--on-active",
    "--timer-property",
    "--type",
    "-p",
    "--property",
  ]);
  const positionals: string[] = [];
  for (let i = 0; i < args.length; i += 1) {
    const tok = args[i] ?? "";
    if (skipValueFlags.has(tok)) {
      i += 1;
      continue;
    }
    if (tok.startsWith("-")) continue;
    positionals.push(tok);
  }
  const sub = positionals[0] ?? "";
  const verb = sub ? `${execName} ${sub}` : execName;
  const targets = positionals.slice(1).map((tok) => compactPathToken(tok));
  return { verb, target: joinTargets(targets, 2) };
}

function distillFileOrGenericTool(execName: string, args: string[]): { verb: string; target: string } {
  const valueFlagsByExec: Record<string, Set<string>> = {
    head: new Set(["-n", "-c"]),
    tail: new Set(["-n", "-c"]),
    sed: new Set(["-e", "-f"]),
    find: new Set(["-maxdepth", "-mindepth", "-type", "-name", "-iname", "-path", "-size"]),
    curl: new Set(["-X", "-H", "-d", "--data", "-o", "--output", "-u", "--max-time"]),
    rustfmt: new Set(["--edition", "--config-path"]),
    python: new Set(["-m", "-c"]),
    python3: new Set(["-m", "-c"]),
    node: new Set(["-e", "--eval"]),
  };
  const valueFlags = valueFlagsByExec[execName] ?? new Set<string>();
  const positionals: string[] = [];

  for (let i = 0; i < args.length; i += 1) {
    const tok = args[i] ?? "";
    if (tok === "--") {
      positionals.push(...args.slice(i + 1));
      break;
    }
    if (valueFlags.has(tok)) {
      const val = args[i + 1];
      if ((execName === "python" || execName === "python3") && tok === "-m" && val) {
        positionals.push(val);
      }
      i += 1;
      continue;
    }
    if (tok.startsWith("-")) continue;
    positionals.push(tok);
  }

  // `sed -n '1p' file.txt`: skip the inline sed expression when a file operand follows.
  const filtered =
    execName === "sed" && positionals.length >= 2 && !positionals[0]!.includes("/")
      ? positionals.slice(1)
      : positionals;

  const targets = filtered.map((tok) => compactPathToken(tok));
  return { verb: execName, target: joinTargets(targets, 2) };
}

function distillSegmentTokens(tokens: string[]): { verb: string; target: string } {
  const execName = normalizeExecutableName(tokens[0] ?? "");
  const args = tokens.slice(1);

  if (execName === "cargo") return distillCargo(args);
  if (execName === "npm" || execName === "pnpm" || execName === "yarn" || execName === "bun") {
    return distillPackageManager(execName, args);
  }
  if (execName === "git") return distillGit(args);
  if (execName === "gh") return distillGh(args);
  if (execName === "rg" || execName === "grep" || execName === "egrep" || execName === "fgrep") {
    return distillSearch(execName, args);
  }
  if (execName === "go" || execName === "systemctl" || execName === "docker" || execName === "kubectl" || execName === "uv") {
    return distillSubcommandTool(execName, args);
  }
  return distillFileOrGenericTool(execName, args);
}

export function distillExecuteCommand(command: unknown): DistilledExecuteCommand {
  const raw = unwrapExecuteCommand(command).trim();
  if (!raw) {
    return { verb: "", target: "", raw: "" };
  }

  const segments = splitTopLevelSegments(raw).filter((seg) => !seg.startsWith("#"));
  const primaryGroups: string[][] = [];
  let fallbackTokens: string[] = [];

  for (const segment of segments) {
    const tokens = stripLeadingEnvAssignments(tokenizeSegment(segment));
    if (tokens.length === 0) continue;
    if (fallbackTokens.length === 0) fallbackTokens = tokens;
    const head = normalizeExecutableName(tokens[0] ?? "");
    if (!PREAMBLE_COMMANDS.has(head) && !ENV_ASSIGNMENT_RE.test(tokens[0] ?? "")) {
      primaryGroups.push(tokens);
    }
  }

  const primaryTokens = primaryGroups[0] ?? fallbackTokens;
  if (primaryTokens.length === 0) {
    return { verb: truncateToken(raw, 40), target: "", raw };
  }

  const result = distillSegmentTokens(primaryTokens);
  let target = result.target;

  if (primaryGroups.length > 1) {
    const extraVerbs: string[] = [];
    for (const group of primaryGroups.slice(1)) {
      const stage = distillSegmentTokens(group).verb.trim();
      if (!stage || stage === result.verb || extraVerbs.includes(stage)) continue;
      extraVerbs.push(stage);
    }
    if (extraVerbs.length > 0) {
      const shownExtras = extraVerbs.slice(0, 2);
      const hiddenCount = extraVerbs.length - shownExtras.length;
      const parts = [target, ...shownExtras, ...(hiddenCount > 0 ? [`+${hiddenCount}`] : [])].filter(Boolean);
      target = parts.join(" · ");
    }
  }

  return {
    verb: result.verb || truncateToken(raw, 40),
    target,
    raw,
  };
}
