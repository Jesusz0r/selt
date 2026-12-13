/**
 * Canonical permission rules, bash command classification, MCP / sensitive-path
 * gates, and per-project persisted rule store for agent-core.
 */
import { randomUUID } from "node:crypto";
import { closeSync, mkdirSync, openSync, readSync, renameSync, rmSync, statSync, writeFileSync } from "node:fs";
import { basename, dirname, join } from "node:path";
import {
  addPermissionRule,
  emptyProjectPermissionRules,
  normalizeBashPrefixRule,
  normalizeProjectPermissionRules,
  sanitizePermissionMode,
  type AgentPermissionMode,
  type PermissionRuleKind,
  type ProjectPermissionRules,
} from "../../shared/permissions.ts";

export {
  AGENT_PERMISSION_MODES,
  emptyProjectPermissionRules,
  normalizeBashPrefixRule,
  normalizeMcpRule,
  normalizePermissionRule,
  normalizePreviewOriginRule,
  normalizeProjectPermissionRules,
  sanitizePermissionMode,
  type AgentPermissionMode,
  type PermissionRuleKind,
  type ProjectPermissionRules,
} from "../../shared/permissions.ts";

export type PermissionMode = AgentPermissionMode;

export const MAX_PROJECT_PERMISSIONS_BYTES = 64 * 1024;

export function parseInitialPermissionMode(raw: string | undefined): PermissionMode {
  if (raw === "all" || raw === "always") return "always";
  return sanitizePermissionMode(raw, "ask");
}

const DESTRUCTIVE_BINS = new Set([
  "sudo",
  "doas",
  "su",
  "rm",
  "rmdir",
  "unlink",
  "shred",
  "truncate",
  "mkfs",
  "fdisk",
  "parted",
  "shutdown",
  "reboot",
  "halt",
  "poweroff",
  "chmod",
  "chown",
  "kill",
  "pkill",
  "killall",
  "eval",
  "exec",
  "source",
]);

const WRAPPER_BINS = new Set(["env", "command", "builtin", "noglob", "nohup", "time"]);
const SHELL_BINS = new Set(["sh", "bash", "zsh", "ksh", "csh", "dash"]);
const SCRIPT_RUNTIME_BINS = new Set(["node", "ruby", "perl", "sh", "bash", "zsh", "ksh", "csh", "dash"]);

const MULTI_SUBCOMMAND_BINS = new Set([
  "git",
  "npm",
  "pnpm",
  "yarn",
  "bun",
  "cargo",
  "docker",
  "gh",
  "kubectl",
  "go",
  "uv",
  "npx",
  "python",
  "python3",
  "node",
  "swift",
  "brew",
]);

const PACKAGE_RUNNERS = new Set(["npm", "pnpm", "yarn", "bun"]);
const ENV_ASSIGN_RE = /^[A-Za-z_][A-Za-z0-9_]*=/;

interface ParsedSegment {
  separatorBefore: string | null;
  tokens: string[];
  rawTokens: string[];
}

interface ParsedBashCommand {
  hasCommandSubstitution: boolean;
  redirectionTargets: string[];
  segments: ParsedSegment[];
}

function unquoteToken(raw: string): string {
  let out = "";
  let quote: "'" | '"' | null = null;
  for (let i = 0; i < raw.length; i++) {
    const ch = raw[i]!;
    if (quote === "'") {
      if (ch === "'") quote = null;
      else out += ch;
      continue;
    }
    if (quote === '"') {
      if (ch === '"') {
        quote = null;
      } else if (ch === "\\" && i + 1 < raw.length && ['"', "\\", "$", "`"].includes(raw[i + 1]!)) {
        out += raw[++i];
      } else {
        out += ch;
      }
      continue;
    }
    if (ch === "'" || ch === '"') {
      quote = ch;
      continue;
    }
    if (ch === "\\" && i + 1 < raw.length) {
      out += raw[++i];
      continue;
    }
    out += ch;
  }
  return out;
}

function scanBashCommand(command: string): ParsedBashCommand {
  const text = command.replace(/\\\n/g, " ");
  let quote: "'" | '"' | null = null;
  let current = "";
  let tokens: string[] = [];
  let pendingSep: string | null = null;
  let expectingRedirectTarget = false;
  let hasCommandSubstitution = false;
  const redirectionTargets: string[] = [];
  const segments: ParsedSegment[] = [];

  const flushToken = (): void => {
    if (!current) return;
    const unquoted = unquoteToken(current);
    if (expectingRedirectTarget) {
      redirectionTargets.push(unquoted);
      expectingRedirectTarget = false;
    } else {
      tokens.push(current);
    }
    current = "";
  };

  const flushSegment = (nextSep: string): void => {
    flushToken();
    if (tokens.length > 0) {
      segments.push({
        separatorBefore: pendingSep,
        rawTokens: tokens,
        tokens: tokens.map(unquoteToken),
      });
    }
    tokens = [];
    pendingSep = nextSep;
  };

  for (let i = 0; i < text.length; i++) {
    const ch = text[i]!;
    const next = text[i + 1] ?? "";

    if (quote === "'") {
      current += ch;
      if (ch === "'") quote = null;
      continue;
    }
    if (quote === '"') {
      if (ch === "`" || (ch === "$" && next === "(")) {
        hasCommandSubstitution = true;
      }
      if (ch === "\\" && i + 1 < text.length) {
        current += ch + text[++i];
        continue;
      }
      current += ch;
      if (ch === '"') quote = null;
      continue;
    }

    if (ch === "'" || ch === '"') {
      quote = ch;
      current += ch;
      continue;
    }
    if (ch === "\\" && i + 1 < text.length) {
      current += ch + text[++i];
      continue;
    }
    if (ch === "`" || (ch === "$" && next === "(")) {
      hasCommandSubstitution = true;
    }
    if (ch === "\n" || ch === ";") {
      flushSegment(ch);
      continue;
    }
    if (ch === "&" && next === "&") {
      flushSegment("&&");
      i++;
      continue;
    }
    if (ch === "|" && next === "|") {
      flushSegment("||");
      i++;
      continue;
    }
    if (ch === "|") {
      flushSegment("|");
      continue;
    }
    if (ch === "&" && next === ">") {
      flushToken();
      expectingRedirectTarget = true;
      i += text[i + 2] === ">" ? 2 : 1;
      continue;
    }
    if (ch === "&" && expectingRedirectTarget && current === "") {
      current += ch;
      continue;
    }
    if (ch === "&") {
      flushSegment("&");
      continue;
    }
    if ((ch === ">" || (/^\d$/.test(current) && ch === ">")) && !expectingRedirectTarget) {
      if (current && !/^\d$/.test(current)) flushToken();
      else current = "";
      expectingRedirectTarget = true;
      if (next === ">") i++;
      continue;
    }
    if (/\s/.test(ch)) {
      flushToken();
      continue;
    }
    current += ch;
  }

  flushToken();
  if (tokens.length > 0) {
    segments.push({
      separatorBefore: pendingSep,
      rawTokens: tokens,
      tokens: tokens.map(unquoteToken),
    });
  }

  return { hasCommandSubstitution, redirectionTargets, segments };
}

function redirectTargetEscapesCwd(target: string): boolean {
  if (!target) return false;
  if (target === "/dev/null" || target.startsWith("&")) return false;
  if (target.startsWith("/") || target === "~" || target.startsWith("~/") || target.startsWith("$HOME")) {
    return true;
  }
  return target === ".." || target.startsWith("../") || target.includes("/../");
}

function cmdBase(token: string): string {
  const slash = token.lastIndexOf("/");
  const base = slash >= 0 ? token.slice(slash + 1) : token;
  return base.toLowerCase();
}

function stripLeadingEnvAndWrappers(tokens: readonly string[]): {
  rawCmd: string;
  cmd: string;
  args: string[];
} | null {
  let i = 0;
  while (i < tokens.length) {
    const tok = tokens[i]!;
    if (ENV_ASSIGN_RE.test(tok)) {
      i++;
      continue;
    }
    const base = cmdBase(tok);
    if (WRAPPER_BINS.has(base)) {
      i++;
      while (i < tokens.length && (tokens[i]!.startsWith("-") || (base === "env" && ENV_ASSIGN_RE.test(tokens[i]!)))) {
        i++;
      }
      continue;
    }
    break;
  }
  if (i >= tokens.length) return null;
  const rawCmd = tokens[i]!;
  return { rawCmd, cmd: cmdBase(rawCmd), args: tokens.slice(i + 1) };
}

function isScriptRuntime(cmd: string): boolean {
  return SCRIPT_RUNTIME_BINS.has(cmd) || /^python\d*(?:\.\d+)*$/.test(cmd);
}

function isDangerousGitArgs(args: readonly string[]): boolean {
  let i = 0;
  while (i < args.length) {
    const arg = args[i]!;
    if (arg === "-C" || arg === "-c" || arg === "--git-dir" || arg === "--work-tree" || arg === "--namespace") {
      i += 2;
      continue;
    }
    if (arg.startsWith("-")) {
      i += 1;
      continue;
    }
    break;
  }
  const sub = args[i]?.toLowerCase() ?? "";
  const rest = args.slice(i + 1);
  if (sub === "clean" || sub === "restore" || sub === "push" || sub === "rebase") return true;
  if (sub === "reset") return rest.some((a) => a === "--hard");
  if (sub === "checkout") return rest.includes("--");
  if (sub === "branch") return rest.some((a) => a === "-D" || a === "--delete");
  if (sub === "tag") return rest.some((a) => a === "-d" || a === "--delete");
  return false;
}

function isDangerousCurlArgs(args: readonly string[]): boolean {
  for (let i = 0; i < args.length; i++) {
    const a = args[i]!;
    const upper = a.toUpperCase();
    if (/^-X(?:POST|PUT|PATCH|DELETE)$/.test(upper)) return true;
    if ((a === "-X" || a === "--request") && i + 1 < args.length) {
      if (/^(?:POST|PUT|PATCH|DELETE)$/i.test(args[i + 1]!)) return true;
    }
    if (/^--request=(?:POST|PUT|PATCH|DELETE)$/i.test(a)) return true;
    if (
      a === "-d" || a === "-T" || a === "-F" ||
      a === "--data" || a === "--data-raw" || a === "--data-binary" || a === "--data-urlencode" ||
      a === "--upload-file" || a === "--form" ||
      a.startsWith("-d") || a.startsWith("--data=") || a.startsWith("--data-raw=") || a.startsWith("--data-binary=")
    ) {
      return true;
    }
  }
  return false;
}

function isDangerousWgetArgs(args: readonly string[]): boolean {
  for (let i = 0; i < args.length; i++) {
    const a = args[i]!;
    if (
      a === "--post-data" || a === "--post-file" ||
      a.startsWith("--post-data=") || a.startsWith("--post-file=") ||
      /^--method=(?:POST|PUT|PATCH|DELETE)$/i.test(a)
    ) {
      return true;
    }
    if (a === "--method" && i + 1 < args.length && /^(?:POST|PUT|PATCH|DELETE)$/i.test(args[i + 1]!)) {
      return true;
    }
  }
  return false;
}

function isDangerousSegment(rawCmd: string, cmd: string, args: readonly string[]): boolean {
  if (rawCmd === "." || DESTRUCTIVE_BINS.has(cmd)) return true;
  if (cmd === "xargs") {
    let i = 0;
    while (i < args.length && args[i]!.startsWith("-")) {
      const f = args[i]!;
      if (f === "-I" || f === "-J" || f === "-n" || f === "-P" || f === "-L" || f === "-d" || f === "-s") {
        i += 2;
      } else {
        i += 1;
      }
    }
    if (i < args.length) {
      const target = cmdBase(args[i]!);
      if (DESTRUCTIVE_BINS.has(target) || SHELL_BINS.has(target)) return true;
    }
    return false;
  }
  if (cmd === "dd") return args.some((a) => a.toLowerCase().startsWith("of="));
  if (cmd === "find") return args.some((a) => a === "-delete" || a === "-exec" || a === "-execdir" || a === "-ok");
  if (cmd === "git") return isDangerousGitArgs(args);
  if (PACKAGE_RUNNERS.has(cmd)) return args[0]?.toLowerCase() === "publish";
  if (cmd === "gh") {
    const pair = `${args[0]?.toLowerCase() ?? ""} ${args[1]?.toLowerCase() ?? ""}`;
    return pair === "pr merge" || pair === "issue delete" || pair === "release create" || pair === "release delete" || pair === "repo delete";
  }
  if (cmd === "docker") {
    const sub = args[0]?.toLowerCase() ?? "";
    const pair = `${sub} ${args[1]?.toLowerCase() ?? ""}`;
    return sub === "rm" || sub === "rmi" || pair === "volume rm" || pair === "system prune";
  }
  if (cmd === "curl") return isDangerousCurlArgs(args);
  if (cmd === "wget") return isDangerousWgetArgs(args);
  if (isScriptRuntime(cmd)) {
    return args.some((a) => a === "--eval" || a.startsWith("--eval=") || /^-[A-Za-z]*[ce][A-Za-z]*$/.test(a));
  }
  return false;
}

export function isDangerousBash(command: string): boolean {
  const parsed = scanBashCommand(command);
  if (parsed.hasCommandSubstitution) return true;
  if (parsed.redirectionTargets.some(redirectTargetEscapesCwd)) return true;

  let sawNetworkFetchBeforePipe = false;
  for (const segment of parsed.segments) {
    if (segment.separatorBefore !== "|") sawNetworkFetchBeforePipe = false;
    const stripped = stripLeadingEnvAndWrappers(segment.tokens);
    if (!stripped) continue;
    if (isDangerousSegment(stripped.rawCmd, stripped.cmd, stripped.args)) return true;
    if (segment.separatorBefore === "|" && sawNetworkFetchBeforePipe && SHELL_BINS.has(stripped.cmd)) {
      return true;
    }
    if (stripped.cmd === "curl" || stripped.cmd === "wget") {
      sawNetworkFetchBeforePipe = true;
    }
  }
  return false;
}

const SAFE_PIPE_FILTERS = new Set([
  "head",
  "tail",
  "wc",
  "grep",
  "egrep",
  "fgrep",
  "rg",
  "sort",
  "uniq",
  "cut",
  "tr",
  "cat",
  "jq",
  "nl",
  "column",
]);

function isBenignRedirectionTarget(target: string): boolean {
  return target === "/dev/null" || /^&\d+$/.test(target);
}

function isSafePipeFilter(cmd: string, args: readonly string[]): boolean {
  if (!SAFE_PIPE_FILTERS.has(cmd)) return false;
  if (cmd === "sort") {
    return !args.some((a) => a === "-o" || a === "--output" || a.startsWith("--output="));
  }
  return true;
}

function isSafeFallback(cmd: string, args: readonly string[]): boolean {
  return (cmd === "true" || cmd === "false") && args.length === 0;
}

/** Suggest a reusable prefix rule for an interactive approval prompt, or null when not safe to generalize. */
export function bashCommandPrefix(command: string): string | null {
  if (!command.trim() || isDangerousBash(command)) return null;
  const parsed = scanBashCommand(command);
  if (parsed.redirectionTargets.some((t) => !isBenignRedirectionTarget(t)) || parsed.segments.length === 0) {
    return null;
  }
  for (let i = 1; i < parsed.segments.length; i++) {
    const seg = parsed.segments[i]!;
    const strippedTail = stripLeadingEnvAndWrappers(seg.tokens);
    if (!strippedTail) return null;
    if (seg.separatorBefore === "|") {
      if (!isSafePipeFilter(strippedTail.cmd, strippedTail.args)) return null;
      continue;
    }
    if (seg.separatorBefore === "||") {
      if (!isSafeFallback(strippedTail.cmd, strippedTail.args)) return null;
      continue;
    }
    return null;
  }
  const stripped = stripLeadingEnvAndWrappers(parsed.segments[0]!.tokens);
  if (!stripped) return null;
  const { cmd, args } = stripped;
  if (!cmd || SHELL_BINS.has(cmd)) return null;

  const firstArg = args[0];
  const secondArg = args[1];
  if (
    PACKAGE_RUNNERS.has(cmd) &&
    firstArg === "run" &&
    secondArg &&
    !secondArg.startsWith("-")
  ) {
    return normalizeBashPrefixRule(`${cmd} run ${secondArg}`);
  }
  if (MULTI_SUBCOMMAND_BINS.has(cmd) && firstArg && !firstArg.startsWith("-")) {
    return normalizeBashPrefixRule(`${cmd} ${firstArg}`);
  }
  return normalizeBashPrefixRule(cmd);
}

/** True when every `&&` / newline segment matches one normalized prefix rule without dangerous constructs. */
export function matchesBashAllowRules(command: string, allowPrefixes: readonly string[]): boolean {
  if (allowPrefixes.length === 0 || isDangerousBash(command)) return false;
  const parsed = scanBashCommand(command);
  if (parsed.redirectionTargets.some((t) => !isBenignRedirectionTarget(t)) || parsed.segments.length === 0) {
    return false;
  }

  const normalizedRules = allowPrefixes
    .map((rule) => normalizeBashPrefixRule(rule))
    .filter((rule): rule is string => Boolean(rule))
    .map((rule) => rule.split(" "));
  if (normalizedRules.length === 0) return false;

  for (const segment of parsed.segments) {
    const stripped = stripLeadingEnvAndWrappers(segment.tokens);
    if (!stripped) return false;
    const normTokens = [stripped.cmd, ...stripped.args];
    const matchesRule = normalizedRules.some(
      (ruleTokens) =>
        normTokens.length >= ruleTokens.length &&
        ruleTokens.every((tok, idx) => normTokens[idx] === tok),
    );
    if (segment.separatorBefore === "|") {
      if (!isSafePipeFilter(stripped.cmd, stripped.args) && !matchesRule) return false;
      continue;
    }
    if (segment.separatorBefore === "||") {
      if (!isSafeFallback(stripped.cmd, stripped.args) && !matchesRule) return false;
      continue;
    }
    if (
      segment.separatorBefore !== null &&
      segment.separatorBefore !== "&&" &&
      segment.separatorBefore !== "\n"
    ) {
      return false;
    }
    if (!matchesRule) return false;
  }
  return true;
}

export function shouldAskPermission(
  mode: PermissionMode,
  command: string,
  allowPrefixes: readonly string[] = [],
): boolean {
  if (mode === "always") return false;
  if (mode === "dangerous") return isDangerousBash(command);
  return !matchesBashAllowRules(command, allowPrefixes);
}

const SAFE_ENV_SUFFIXES = new Set([".env.example", ".env.sample", ".env.template", ".env.dist", ".env.schema"]);

export function isSensitiveRepoPath(relPath: string): boolean {
  const normalized = relPath.replace(/\\/g, "/").replace(/^(?:\.\/)+/, "");
  if (!normalized) return false;
  const base = basename(normalized).toLowerCase();
  if ((base === ".env" || base.startsWith(".env.")) && !SAFE_ENV_SUFFIXES.has(base)) {
    return true;
  }
  if (
    normalized.startsWith(".git/hooks/") ||
    normalized === ".git/config" ||
    normalized.includes("/.git/hooks/") ||
    normalized.endsWith("/.git/config")
  ) {
    return true;
  }
  if (base === "id_rsa" || base === "id_ed25519" || base === "id_ecdsa") return true;
  if (base === ".npmrc" || base === ".pypirc" || base === ".netrc") return true;
  return base.endsWith(".pem") || base.endsWith(".key");
}

export function mcpToolNeedsApproval(
  tool: {
    server: string;
    original: string;
    annotations?: { readOnlyHint?: boolean; destructiveHint?: boolean };
  },
  mode: PermissionMode,
  mcpAllow: readonly string[],
): boolean {
  if (mode === "always") return false;
  const annotations = tool.annotations;
  if (mode === "dangerous" && annotations?.destructiveHint !== true) {
    return false;
  }
  if (annotations?.readOnlyHint === true && annotations.destructiveHint !== true) {
    return false;
  }
  const exact = `${tool.server}/${tool.original}`;
  if (mcpAllow.includes(exact)) return false;
  if (annotations?.destructiveHint !== true && mcpAllow.includes(`${tool.server}/*`)) {
    return false;
  }
  return true;
}

/** Per-project persisted permission rule store shared by agent-core and Electron main. */
export class ProjectPermissionsStore {
  private cached: ProjectPermissionRules = emptyProjectPermissionRules();
  private cachedIno: number | null = null;
  private cachedMtimeMs: number | null = null;
  private cachedSize: number | null = null;
  private readonly filePath: string | null;

  constructor(filePath: string | null) {
    this.filePath = filePath;
  }

  get isFileBacked(): boolean {
    return this.filePath !== null;
  }

  private readFromDisk(): void {
    if (!this.filePath) return;
    let st;
    try {
      st = statSync(this.filePath);
    } catch {
      if (this.cachedIno !== null) {
        this.cached = emptyProjectPermissionRules();
        this.cachedIno = null;
        this.cachedMtimeMs = null;
        this.cachedSize = null;
      }
      return;
    }
    if (!st.isFile() || st.size > MAX_PROJECT_PERMISSIONS_BYTES) {
      this.cached = emptyProjectPermissionRules();
      this.cachedIno = st.ino;
      this.cachedMtimeMs = st.mtimeMs;
      this.cachedSize = st.size;
      return;
    }
    if (st.ino === this.cachedIno && st.mtimeMs === this.cachedMtimeMs && st.size === this.cachedSize) {
      return;
    }
    try {
      const fd = openSync(this.filePath, "r");
      try {
        const buf = Buffer.alloc(st.size);
        let offset = 0;
        while (offset < st.size) {
          const n = readSync(fd, buf, offset, st.size - offset, offset);
          if (n <= 0) break;
          offset += n;
        }
        const parsed = JSON.parse(buf.subarray(0, offset).toString("utf8"));
        this.cached = normalizeProjectPermissionRules(parsed);
      } finally {
        closeSync(fd);
      }
      this.cachedIno = st.ino;
      this.cachedMtimeMs = st.mtimeMs;
      this.cachedSize = st.size;
    } catch {
      this.cached = emptyProjectPermissionRules();
    }
  }

  private writeToDisk(next: ProjectPermissionRules): void {
    if (!this.filePath) return;
    const dir = dirname(this.filePath);
    const tmp = join(dir, `.permissions.${process.pid}.${randomUUID()}.tmp`);
    try {
      mkdirSync(dir, { recursive: true, mode: 0o700 });
      writeFileSync(tmp, `${JSON.stringify(next, null, 2)}\n`, { mode: 0o600 });
      renameSync(tmp, this.filePath);
      const st = statSync(this.filePath);
      this.cachedIno = st.ino;
      this.cachedMtimeMs = st.mtimeMs;
      this.cachedSize = st.size;
    } catch {
      try {
        rmSync(tmp, { force: true });
      } catch {
        /* ignore cleanup error */
      }
    }
  }

  rules(): ProjectPermissionRules {
    this.readFromDisk();
    return this.cached;
  }

  allow(kind: PermissionRuleKind, rawValue: string): boolean {
    const current = this.rules();
    const { rules: next, added } = addPermissionRule(current, kind, rawValue);
    if (!added) return false;
    this.cached = next;
    this.writeToDisk(next);
    return true;
  }

  clear(): void {
    this.cached = emptyProjectPermissionRules();
    this.writeToDisk(this.cached);
  }

  hasPreviewOrigin(origin: string): boolean {
    return this.rules().previewOrigins.includes(origin);
  }
}
