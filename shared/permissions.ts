/**
 * Canonical permission modes and per-project allow-rule shapes shared across
 * agent-core, Electron main, preload, and the renderer Settings UI.
 */

export const AGENT_PERMISSION_MODES = ["ask", "dangerous", "always"] as const;
export type AgentPermissionMode = (typeof AGENT_PERMISSION_MODES)[number];
export type PermissionRuleKind = "bash" | "mcp" | "preview";

export interface ProjectPermissionRules {
  bashAllow: string[];
  mcpAllow: string[];
  previewOrigins: string[];
}

export interface ProjectPermissionsSnapshot {
  projectName: string | null;
  rules: ProjectPermissionRules;
}

export const MAX_PERMISSION_RULES_PER_KIND = 100;

const BASH_META_RE = /[;&|`$><\\\n\r]/;
const CONTROL_CHARS_RE = /[\x00-\x1f\x7f]/;
const MCP_RULE_RE = /^([^\s/]+)\/([^\s/]+)$/;

export function emptyProjectPermissionRules(): ProjectPermissionRules {
  return {
    bashAllow: [],
    mcpAllow: [],
    previewOrigins: [],
  };
}

export function sanitizePermissionMode(
  raw: unknown,
  fallback: AgentPermissionMode = "ask",
): AgentPermissionMode {
  if (typeof raw !== "string") return fallback;
  const trimmed = raw.trim();
  return (AGENT_PERMISSION_MODES as readonly string[]).includes(trimmed)
    ? (trimmed as AgentPermissionMode)
    : fallback;
}

export function normalizeBashPrefixRule(raw: string): string | null {
  if (typeof raw !== "string") return null;
  const collapsed = raw.trim().replace(/\s+/g, " ");
  if (!collapsed || collapsed.length > 128) return null;
  if (CONTROL_CHARS_RE.test(collapsed) || BASH_META_RE.test(collapsed)) return null;
  return collapsed;
}

export function normalizeMcpRule(raw: string): string | null {
  if (typeof raw !== "string") return null;
  const trimmed = raw.trim();
  if (!trimmed || trimmed.length > 160 || CONTROL_CHARS_RE.test(trimmed)) return null;
  const match = MCP_RULE_RE.exec(trimmed);
  if (!match) return null;
  const server = match[1]!;
  const tool = match[2]!;
  if (!server || !tool) return null;
  return `${server}/${tool}`;
}

export function normalizePreviewOriginRule(raw: string): string | null {
  if (typeof raw !== "string") return null;
  const trimmed = raw.trim();
  if (!trimmed || trimmed.length > 512 || CONTROL_CHARS_RE.test(trimmed)) return null;
  try {
    const parsed = new URL(trimmed);
    if (parsed.protocol !== "http:" && parsed.protocol !== "https:") return null;
    return parsed.origin;
  } catch {
    return null;
  }
}

export function normalizePermissionRule(kind: PermissionRuleKind, raw: string): string | null {
  if (kind === "bash") return normalizeBashPrefixRule(raw);
  if (kind === "mcp") return normalizeMcpRule(raw);
  return normalizePreviewOriginRule(raw);
}

function dedupeCapped(values: unknown, normalize: (raw: string) => string | null): string[] {
  if (!Array.isArray(values)) return [];
  const seen = new Set<string>();
  const out: string[] = [];
  for (const entry of values) {
    if (typeof entry !== "string") continue;
    const norm = normalize(entry);
    if (!norm || seen.has(norm)) continue;
    seen.add(norm);
    out.push(norm);
    if (out.length >= MAX_PERMISSION_RULES_PER_KIND) break;
  }
  return out;
}

export function normalizeProjectPermissionRules(raw: unknown): ProjectPermissionRules {
  const input = raw && typeof raw === "object" && !Array.isArray(raw)
    ? (raw as Record<string, unknown>)
    : {};
  return {
    bashAllow: dedupeCapped(input.bashAllow, normalizeBashPrefixRule),
    mcpAllow: dedupeCapped(input.mcpAllow, normalizeMcpRule),
    previewOrigins: dedupeCapped(input.previewOrigins, normalizePreviewOriginRule),
  };
}

function ruleKey(kind: PermissionRuleKind): keyof ProjectPermissionRules {
  if (kind === "bash") return "bashAllow";
  if (kind === "mcp") return "mcpAllow";
  return "previewOrigins";
}

export function addPermissionRule(
  rules: ProjectPermissionRules,
  kind: PermissionRuleKind,
  rawValue: string,
): { rules: ProjectPermissionRules; added: boolean } {
  const norm = normalizePermissionRule(kind, rawValue);
  if (!norm) return { rules, added: false };
  const key = ruleKey(kind);
  const current = rules[key];
  if (current.includes(norm) || current.length >= MAX_PERMISSION_RULES_PER_KIND) {
    return { rules, added: false };
  }
  return {
    rules: {
      ...rules,
      [key]: [...current, norm],
    },
    added: true,
  };
}

export function removePermissionRule(
  rules: ProjectPermissionRules,
  kind: PermissionRuleKind,
  rawValue: string,
): { rules: ProjectPermissionRules; removed: boolean } {
  const norm = normalizePermissionRule(kind, rawValue) ?? rawValue.trim();
  const key = ruleKey(kind);
  const current = rules[key];
  const filtered = current.filter((item) => item !== norm);
  if (filtered.length === current.length) return { rules, removed: false };
  return {
    rules: {
      ...rules,
      [key]: filtered,
    },
    removed: true,
  };
}
