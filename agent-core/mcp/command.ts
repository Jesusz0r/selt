/**
 * `/mcp` status text, preset listing, and slash parsing.
 *
 * Config mutation stays in config.ts; OAuth PKCE lives in oauth.ts.
 */
import { MCP_CATALOG, findMcpPreset } from "./catalog.ts";
import { type McpConfigEdit, type McpInventoryEntry } from "./config.ts";
import { type McpServerReport } from "./client.ts";


export const MCP_SLASH_USAGE = [
  "/mcp                                 list servers",
  "/mcp presets                         list built-in dev MCP presets",
  `/mcp add <preset> [--token <tok>]   add preset (${MCP_CATALOG.map((p) => p.id).join(", ")})`,
  "/mcp add http <name> <url> [--token <tok>]",
  "/mcp add stdio <name> [--env K=V]... -- <command> [args...]",
  "/mcp auth <name>                     sign in via OAuth 2.1 in browser",
  "/mcp logout <name>                   clear stored OAuth token",
  "/mcp remove|disable|enable <name>",
  "/mcp reconnect                       reconnect all",
  "Tip: use Settings -> MCP for 1-click setup, OAuth sign-in, and connection tests.",
].join("\n");


export type McpSlash =
  | { action: "list" }
  | { action: "presets" }
  | { action: "reconnect" }
  | { action: "add-preset"; presetId: string; token?: string }
  | { action: "auth"; name: string }
  | { action: "logout"; name: string }
  | { action: "edit"; edit: McpConfigEdit };


function splitTail(tail: string): string[] | null {
  const args: string[] = [];
  let index = 0;
  while (index < tail.length) {
    while (index < tail.length && /\s/.test(tail[index] ?? "")) index += 1;
    if (index >= tail.length) break;
    const quote = tail[index] === "\"" || tail[index] === "'" ? tail[index] : "";
    let current = "";
    if (quote) {
      index += 1;
      while (index < tail.length && tail[index] !== quote) {
        if (tail[index] === "\\") {
          index += 1;
          if (index >= tail.length) return null;
        }
        current += tail[index];
        index += 1;
      }
      if (index >= tail.length) return null;
      index += 1;
    } else {
      while (index < tail.length && !/\s/.test(tail[index] ?? "")) {
        current += tail[index];
        index += 1;
      }
    }
    args.push(current);
    if (args.length > 64) return null;
  }
  return args;
}


function parseOptionalTokenFlag(flags: readonly string[]): { ok: true; token?: string } | { ok: false } {
  if (flags.length === 0) return { ok: true };
  if (flags.length === 1 && flags[0]!.startsWith("--token=")) {
    const token = flags[0]!.slice("--token=".length).trim();
    return token ? { ok: true, token } : { ok: false };
  }
  if (flags.length === 2 && (flags[0] === "--token" || flags[0] === "-t")) {
    const token = flags[1]!.trim();
    return token ? { ok: true, token } : { ok: false };
  }
  return { ok: false };
}


function parseEnvFlags(flags: readonly string[]): { ok: true; env: Record<string, string> } | { ok: false } {
  const env: Record<string, string> = {};
  for (let i = 0; i < flags.length; ) {
    const item = flags[i]!;
    let pair = "";
    if (item === "--env" || item === "-e") {
      if (i + 1 >= flags.length) return { ok: false };
      pair = flags[i + 1]!;
      i += 2;
    } else if (item.startsWith("--env=")) {
      pair = item.slice("--env=".length);
      i += 1;
    } else {
      return { ok: false };
    }
    const eq = pair.indexOf("=");
    if (eq <= 0) return { ok: false };
    const key = pair.slice(0, eq).trim();
    const val = pair.slice(eq + 1);
    if (!key || /[\0\n\r\s]/.test(key) || /[\0]/.test(val)) return { ok: false };
    env[key] = val;
  }
  return { ok: true, env };
}


export function parseMcpSlash(line: string): McpSlash | { error: string } {
  const rest = line.trim().replace(/^\/mcp\b/, "").trim();
  if (!rest) return { action: "list" };
  if (rest === "presets" || rest === "catalog") return { action: "presets" };
  if (rest === "reconnect") return { action: "reconnect" };
  const authCmd = /^(auth|logout)\s+(\S+)$/.exec(rest);
  if (authCmd) return { action: authCmd[1] as "auth" | "logout", name: authCmd[2]! };
  const remove = /^(remove|disable|enable)\s+(\S+)$/.exec(rest);
  if (remove) return { action: "edit", edit: { op: remove[1] as "remove" | "disable" | "enable", name: remove[2]! } };
  if (rest.startsWith("add http ")) {
    const parts = splitTail(rest.slice("add http ".length));
    if (!parts || parts.length < 2) return { error: MCP_SLASH_USAGE };
    const [name, url, ...flags] = parts;
    const tok = parseOptionalTokenFlag(flags);
    if (!name || !url || !tok.ok) return { error: MCP_SLASH_USAGE };
    return {
      action: "edit",
      edit: {
        op: "add-http",
        name,
        url,
        ...(tok.token ? { headers: { Authorization: `Bearer ${tok.token}` } } : {}),
      },
    };
  }
  if (rest.startsWith("add stdio ")) {
    const tail = rest.slice("add stdio ".length);
    const splitAt = tail.indexOf(" -- ");
    if (splitAt <= 0) return { error: MCP_SLASH_USAGE };
    const left = splitTail(tail.slice(0, splitAt));
    if (!left || left.length === 0 || !left[0]) return { error: MCP_SLASH_USAGE };
    const name = left[0]!;
    const parsedEnv = parseEnvFlags(left.slice(1));
    if (!parsedEnv.ok) return { error: MCP_SLASH_USAGE };
    const argv = splitTail(tail.slice(splitAt + 4));
    if (!argv || argv.length === 0 || !argv[0]) return { error: MCP_SLASH_USAGE };
    return {
      action: "edit",
      edit: {
        op: "add-stdio",
        name,
        command: argv[0],
        args: argv.slice(1),
        ...(Object.keys(parsedEnv.env).length > 0 ? { env: parsedEnv.env } : {}),
      },
    };
  }
  if (rest.startsWith("add ")) {
    const parts = splitTail(rest.slice("add ".length));
    if (!parts || parts.length === 0 || !parts[0]) return { error: MCP_SLASH_USAGE };
    const [target, ...flags] = parts;
    if (target === "http" || target === "stdio") return { error: MCP_SLASH_USAGE };
    const preset = findMcpPreset(target);
    if (!preset) {
      return {
        error: `Unknown MCP preset "${target}". Available presets: ${MCP_CATALOG.map((p) => p.id).join(", ")}\n${MCP_SLASH_USAGE}`,
      };
    }
    const tok = parseOptionalTokenFlag(flags);
    if (!tok.ok) return { error: MCP_SLASH_USAGE };
    return {
      action: "add-preset",
      presetId: preset.id,
      ...(tok.token ? { token: tok.token } : {}),
    };
  }
  return { error: MCP_SLASH_USAGE };
}


const MCP_MENTION_SEPARATOR = /[\s,;]/u;
const MCP_MENTION_OPENING = "\"'`([{<¿¡";
const MCP_MENTION_CLOSING = "\"'`])}>.!?:";

/** Names a prompt actually says. Short names are ignored so ordinary words do not connect a server. */
export function mcpServersNamedIn(text: string, names: readonly string[]): string[] {
  const eligible = names.filter(name => name.length >= 3).map(name => name.toLowerCase());
  if (eligible.length === 0) return [];
  // Prefer complete names over their shorter pieces, including a literal final period.
  eligible.sort((a, b) => b.length - a.length);
  const input = text.toLowerCase();
  // Skip closing prose punctuation in constant time, even for long quote runs.
  const nextNonClosing = new Uint32Array(input.length + 1);
  nextNonClosing[input.length] = input.length;
  for (let index = input.length - 1; index >= 0; index--) {
    nextNonClosing[index] = MCP_MENTION_CLOSING.includes(input[index]!) ? nextNonClosing[index + 1]! : index;
  }
  const found = new Set<string>();
  mentions: for (let index = 0; index < input.length; index++) {
    if (index > 0 && !MCP_MENTION_SEPARATOR.test(input[index - 1]!)) continue;
    let start = index;
    while (start < input.length) {
      for (const name of eligible) {
        if (!input.startsWith(name, start)) continue;
        const end = nextNonClosing[start + name.length]!;
        if (end < input.length && !MCP_MENTION_SEPARATOR.test(input[end]!)) continue;
        found.add(name);
        index = end;
        continue mentions;
      }
      if (!MCP_MENTION_OPENING.includes(input[start]!)) break;
      start += 1;
    }
  }
  return names.filter(name => name.length >= 3 && found.has(name.toLowerCase()));
}


export function formatMcpPresets(entries: readonly McpInventoryEntry[]): string {
  const byName = new Map(entries.map((entry) => [entry.name.toLowerCase(), entry]));
  const lines = MCP_CATALOG.map((preset) => {
    const existing = byName.get(preset.id);
    const status = existing ? (existing.disabled ? "disabled" : `added (${existing.auth})`) : "available";
    const authLabel = preset.auth === "oauth"
      ? "OAuth 2.1"
      : preset.auth === "bearer"
        ? "Token (--token)"
        : preset.auth === "none"
          ? "No auth"
          : "OAuth 2.1 or --token";
    return `  ${preset.id.padEnd(11)} ${preset.label.padEnd(11)} [${status}]  ${authLabel}  ${preset.url}\n    ${preset.description}`;
  });
  return [
    "Built-in MCP presets",
    "Install with: /mcp add <preset> [--token <token>] (or Settings -> MCP)",
    ...lines,
  ].join("\n");
}


export function formatMcpStatus(
  entries: readonly McpInventoryEntry[],
  servers: readonly McpServerReport[] | null,
): string {
  const header = "MCP (~/.selt/agent/mcp.json)\nA prompt that names a server connects it. /mcp reconnect connects all. /mcp presets lists quick installs.";
  if (entries.length === 0) return `${header}\n(no MCP servers — try /mcp presets or Settings -> MCP)`;
  const live = new Map((servers ?? []).map((server) => [server.name, server]));
  const lines = entries.map((entry) => {
    const auth = entry.auth === "none" ? "auth none" : `auth ${entry.auth}`;
    const where = entry.target ? `  ${entry.transport} ${entry.target}` : `  ${entry.transport}`;
    if (entry.transport === "invalid") return `  ${entry.name}  invalid${where}  ${entry.problem ?? "invalid"}  ${auth}`;
    if (entry.disabled) return `  ${entry.name}  disabled${where}  ${auth}`;
    const report = live.get(entry.name);
    if (!servers || !report) return `  ${entry.name}  not connected${where}  ${auth}`;
    if (report.state === "needs-authentication") return `  ${entry.name}  needs authentication (run /mcp auth ${entry.name})${where}  ${auth}`;
    if (report.state === "failed") return `  ${entry.name}  failed${where}  ${auth}`;
    return `  ${entry.name}  connected${where}  ${report.tools} tools  ${auth}`;
  });
  return `${header}\n${lines.join("\n")}`;
}
