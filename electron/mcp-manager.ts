/**
 * Main-process owner for Settings UI MCP configuration, OAuth 2.1, and live test.
 *
 * Delegates config schema, OAuth PKCE, and client handshake strictly to
 * `agent-core/mcp.ts`. Never exposes raw tokens, headers, or env values to
 * the renderer.
 */
import { homedir } from "node:os";
import {
  MAX_MCP_SERVERS,
  MCP_CATALOG,
  authenticateMcpServer,
  editMcpConfig,
  findMcpPreset,
  inspectMcpConfig,
  jailMcpCwd,
  loadMcpConfigs,
  mcpOAuthResourceUrls,
  readMcpConfigFile,
  removeMcpOAuthToken,
  startMcp,
  userMcpPath,
  writeMcpConfigFile,
  type McpConfigEdit,
} from "../agent-core/mcp.js";
import { isRecord } from "../shared/guards.js";
import type {
  McpActionResult,
  McpOverview,
  McpTestResult,
} from "../shared/types.js";

export interface McpManagerDeps {
  homeDir?: () => string;
  projectRoot?: () => string;
  openExternal: (url: string) => Promise<void>;
  resolveGhToken?: () => Promise<string | null>;
  env?: NodeJS.ProcessEnv;
}

function cleanToken(raw: unknown): { ok: true; token: string } | { ok: false; error: string } {
  if (typeof raw !== "string") return { ok: false, error: "Token must be text" };
  const trimmed = raw.trim();
  if (!trimmed || trimmed.length > 4096 || /[\0\r\n]/.test(trimmed)) {
    return { ok: false, error: "Invalid token" };
  }
  return { ok: true, token: trimmed };
}

function parseEnvRecord(raw: unknown): Record<string, string> | null {
  if (raw === undefined) return {};
  if (!isRecord(raw)) return null;
  const out: Record<string, string> = {};
  for (const [key, value] of Object.entries(raw)) {
    if (typeof key !== "string" || typeof value !== "string") return null;
    const trimmedKey = key.trim();
    if (!trimmedKey || trimmedKey.length > 128 || /[\0\r\n\s]/.test(trimmedKey) || /[\0]/.test(value) || value.length > 4096) {
      return null;
    }
    out[trimmedKey] = value;
    if (Object.keys(out).length > 32) return null;
  }
  return out;
}

function formatMcpTestError(state: "failed" | "needs-authentication", errorCode: string): string {
  if (state === "needs-authentication") return "Authentication required";
  switch (errorCode) {
    case "MCP_RESPONSE_TOO_LARGE":
      return "Server response exceeded 4 MB limit";
    case "MCP_INVALID_RESPONSE":
      return "Server returned an invalid MCP response";
    case "MCP_TIMEOUT":
      return "Connection timed out";
    case "MCP_HOST_UNAVAILABLE":
      return "Host could not be resolved or is blocked";
    case "MCP_INVALID_URL":
      return "Invalid server URL";
    case "MCP_CWD_OUTSIDE_PROJECT":
      return "Working directory is outside the project";
    case "HTTP_401":
    case "HTTP_403":
      return `Authentication failed (${errorCode.replace("_", " ")})`;
    default: {
      const httpMatch = /^HTTP_(\d+)$/.exec(errorCode);
      if (httpMatch) return `Server returned HTTP ${httpMatch[1]}`;
      return errorCode;
    }
  }
}

export class McpManager {
  private activeAuthAbort: AbortController | null = null;
  private readonly homeDir: () => string;
  private readonly projectRoot: () => string;
  private readonly openExternal: (url: string) => Promise<void>;
  private readonly resolveGhToken?: () => Promise<string | null>;
  private readonly env: NodeJS.ProcessEnv;

  constructor(deps: McpManagerDeps) {
    this.homeDir = deps.homeDir ?? (() => homedir());
    this.projectRoot = deps.projectRoot ?? (() => homedir());
    this.openExternal = deps.openExternal;
    this.resolveGhToken = deps.resolveGhToken;
    this.env = deps.env ?? process.env;
  }

  list(): McpOverview {
    const home = this.homeDir();
    const configPath = userMcpPath(home);
    const file = readMcpConfigFile(configPath);
    const presets = MCP_CATALOG.map((preset) => ({
      id: preset.id,
      label: preset.label,
      description: preset.description,
      url: preset.url,
      auth: preset.auth,
      ...(preset.tokenLabel ? { tokenLabel: preset.tokenLabel } : {}),
    }));
    if (!file.ok) {
      return {
        ok: false,
        error: file.error,
        presets,
        servers: [],
        maxServers: MAX_MCP_SERVERS,
        configPath,
      };
    }
    const servers = inspectMcpConfig(file.value, mcpOAuthResourceUrls(home)).map((entry) => ({
      name: entry.name,
      disabled: entry.disabled,
      transport: entry.transport,
      auth: entry.auth,
      target: entry.target,
      ...(entry.url ? { url: entry.url } : {}),
      problem: entry.problem,
    }));
    return {
      ok: true,
      presets,
      servers,
      maxServers: MAX_MCP_SERVERS,
      configPath,
    };
  }

  cancelAuth(): void {
    this.activeAuthAbort?.abort();
    this.activeAuthAbort = null;
  }

  private async mutateConfig(edit: McpConfigEdit): Promise<{ ok: true; value: unknown; previous: unknown } | { ok: false; error: string }> {
    const path = userMcpPath(this.homeDir());
    const file = readMcpConfigFile(path);
    if (!file.ok) return { ok: false, error: file.error };
    const edited = editMcpConfig(file.value, edit);
    if (!edited.ok) return { ok: false, error: edited.error };
    try {
      await writeMcpConfigFile(path, edited.value);
      return { ok: true, value: edited.value, previous: file.value };
    } catch (err) {
      return { ok: false, error: err instanceof Error ? err.message : String(err) };
    }
  }

  private async runOAuth(serverUrl: string): Promise<{ ok: true } | { ok: false; error: string; cancelled?: boolean }> {
    this.cancelAuth();
    const abort = new AbortController();
    this.activeAuthAbort = abort;
    try {
      const result = await authenticateMcpServer({
        homeDir: this.homeDir(),
        serverUrl,
        signal: abort.signal,
        openUrl: async (url) => {
          await this.openExternal(url);
        },
      });
      if (result.ok) return { ok: true };
      const cancelled = abort.signal.aborted || result.error === "login cancelled";
      return { ok: false, error: result.error, ...(cancelled ? { cancelled: true } : {}) };
    } finally {
      if (this.activeAuthAbort === abort) this.activeAuthAbort = null;
    }
  }

  async addPreset(presetId: unknown, rawOpts?: unknown): Promise<McpActionResult> {
    if (typeof presetId !== "string" || !presetId.trim()) {
      return { ok: false, error: "Invalid MCP preset", overview: this.list() };
    }
    const preset = findMcpPreset(presetId);
    if (!preset) {
      return { ok: false, error: `Unknown MCP preset "${presetId.trim()}"`, overview: this.list() };
    }
    if (rawOpts !== undefined && !isRecord(rawOpts)) {
      return { ok: false, error: "Invalid preset options", overview: this.list() };
    }
    const opts = isRecord(rawOpts) ? rawOpts : {};
    const authMode = opts.authMode === "token"
      ? "token"
      : opts.authMode === "oauth"
        ? "oauth"
        : opts.authMode === "gh"
          ? "gh"
          : undefined;

    if (authMode === "gh") {
      if (preset.id !== "github") {
        return { ok: false, error: "GitHub CLI auth is only available for the GitHub preset", overview: this.list() };
      }
      const envToken = (this.env.GITHUB_TOKEN || this.env.GH_TOKEN)?.trim();
      const rawToken = envToken || (await this.resolveGhToken?.())?.trim() || "";
      if (!rawToken) {
        return {
          ok: false,
          error: "GitHub CLI not signed in — run `gh auth login` or paste a Personal Access Token",
          overview: this.list(),
        };
      }
      const checked = cleanToken(rawToken);
      if (!checked.ok) return { ok: false, error: checked.error, overview: this.list() };
      const headers = { Authorization: `Bearer ${checked.token}` };
      const existing = this.list().servers.find((server) => server.name === preset.id);
      const saved = existing?.transport === "http"
        ? await this.mutateConfig({ op: "set-headers", name: preset.id, headers })
        : await this.mutateConfig({ op: "add-http", name: preset.id, url: preset.url, headers });
      if (!saved.ok) return { ok: false, error: saved.error, overview: this.list() };
      return { ok: true, overview: this.list() };
    }

    let headers: Record<string, string> | undefined;
    if (authMode === "token" || typeof opts.token === "string") {
      if (preset.auth === "oauth") {
        return {
          ok: false,
          error: `${preset.label} requires browser OAuth sign-in`,
          overview: this.list(),
        };
      }
      const checked = cleanToken(opts.token);
      if (!checked.ok) return { ok: false, error: checked.error, overview: this.list() };
      headers = { Authorization: `Bearer ${checked.token}` };
    } else if (preset.auth === "bearer") {
      return {
        ok: false,
        error: `${preset.label} requires a ${preset.tokenLabel ?? "Bearer token"}`,
        overview: this.list(),
      };
    }

    const saved = await this.mutateConfig({
      op: "add-http",
      name: preset.id,
      url: preset.url,
      ...(headers ? { headers } : {}),
    });
    if (!saved.ok) return { ok: false, error: saved.error, overview: this.list() };

    if (!headers && (preset.auth === "oauth" || preset.auth === "oauth-or-bearer") && authMode !== "token") {
      const auth = await this.runOAuth(preset.url);
      if (!auth.ok) {
        return {
          ok: false,
          error: auth.error,
          ...(auth.cancelled ? { cancelled: true } : {}),
          overview: this.list(),
        };
      }
    }
    return { ok: true, overview: this.list() };
  }

  async addCustom(rawInput: unknown): Promise<McpActionResult> {
    if (!isRecord(rawInput) || (rawInput.mode !== "http" && rawInput.mode !== "stdio")) {
      return { ok: false, error: "Invalid MCP server request", overview: this.list() };
    }
    if (typeof rawInput.name !== "string") {
      return { ok: false, error: "Server name is required", overview: this.list() };
    }
    const name = rawInput.name.trim();

    if (rawInput.mode === "http") {
      if (typeof rawInput.url !== "string" || !rawInput.url.trim()) {
        return { ok: false, error: "Server URL is required", overview: this.list() };
      }
      const url = rawInput.url.trim();
      const authMode = rawInput.authMode === "oauth" || rawInput.authMode === "token" || rawInput.authMode === "none"
        ? rawInput.authMode
        : "none";
      let headers: Record<string, string> | undefined;
      if (authMode === "token") {
        const checked = cleanToken(rawInput.token);
        if (!checked.ok) return { ok: false, error: checked.error, overview: this.list() };
        headers = { Authorization: `Bearer ${checked.token}` };
      }
      const saved = await this.mutateConfig({
        op: "add-http",
        name,
        url,
        ...(headers ? { headers } : {}),
      });
      if (!saved.ok) return { ok: false, error: saved.error, overview: this.list() };
      if (authMode === "oauth") {
        const auth = await this.runOAuth(url);
        if (!auth.ok) {
          return {
            ok: false,
            error: auth.error,
            ...(auth.cancelled ? { cancelled: true } : {}),
            overview: this.list(),
          };
        }
      }
      return { ok: true, overview: this.list() };
    }

    if (typeof rawInput.command !== "string" || !rawInput.command.trim()) {
      return { ok: false, error: "Command is required", overview: this.list() };
    }
    if (!Array.isArray(rawInput.args) || rawInput.args.some((arg) => typeof arg !== "string")) {
      return { ok: false, error: "Invalid command arguments", overview: this.list() };
    }
    const env = parseEnvRecord(rawInput.env);
    if (!env) return { ok: false, error: "Invalid environment variables", overview: this.list() };
    const cwd = typeof rawInput.cwd === "string" && rawInput.cwd.trim() ? rawInput.cwd.trim() : undefined;
    const saved = await this.mutateConfig({
      op: "add-stdio",
      name,
      command: rawInput.command.trim(),
      args: rawInput.args,
      ...(Object.keys(env).length > 0 ? { env } : {}),
      ...(cwd ? { cwd } : {}),
    });
    if (!saved.ok) return { ok: false, error: saved.error, overview: this.list() };
    return { ok: true, overview: this.list() };
  }

  async toggle(name: unknown, enabled: unknown): Promise<McpActionResult> {
    if (typeof name !== "string" || typeof enabled !== "boolean") {
      return { ok: false, error: "Invalid toggle request", overview: this.list() };
    }
    const saved = await this.mutateConfig({ op: enabled ? "enable" : "disable", name });
    if (!saved.ok) return { ok: false, error: saved.error, overview: this.list() };
    return { ok: true, overview: this.list() };
  }

  async remove(name: unknown): Promise<McpActionResult> {
    if (typeof name !== "string") {
      return { ok: false, error: "Invalid remove request", overview: this.list() };
    }
    const saved = await this.mutateConfig({ op: "remove", name });
    if (!saved.ok) return { ok: false, error: saved.error, overview: this.list() };
    const prevUrl = inspectMcpConfig(saved.previous).find((entry) => entry.name === name)?.url;
    if (prevUrl) {
      const stillUsed = inspectMcpConfig(saved.value).some((entry) => entry.url === prevUrl);
      if (!stillUsed) await removeMcpOAuthToken(this.homeDir(), prevUrl);
    }
    return { ok: true, overview: this.list() };
  }

  async auth(name: unknown): Promise<McpActionResult> {
    if (typeof name !== "string" || !name.trim()) {
      return { ok: false, error: "Invalid server name", overview: this.list() };
    }
    const server = this.list().servers.find((item) => item.name === name);
    if (!server) return { ok: false, error: `No MCP server ${name}`, overview: this.list() };
    if (server.transport !== "http" || !server.url) {
      return { ok: false, error: `${name} is not a valid HTTP MCP server`, overview: this.list() };
    }
    const result = await this.runOAuth(server.url);
    if (!result.ok) {
      return {
        ok: false,
        error: result.error,
        ...(result.cancelled ? { cancelled: true } : {}),
        overview: this.list(),
      };
    }
    return { ok: true, overview: this.list() };
  }

  async logout(name: unknown): Promise<McpActionResult> {
    if (typeof name !== "string" || !name.trim()) {
      return { ok: false, error: "Invalid server name", overview: this.list() };
    }
    const server = this.list().servers.find((item) => item.name === name);
    if (!server) return { ok: false, error: `No MCP server ${name}`, overview: this.list() };
    if (server.transport !== "http" || !server.url) {
      return { ok: false, error: `${name} is not a valid HTTP MCP server`, overview: this.list() };
    }
    await removeMcpOAuthToken(this.homeDir(), server.url);
    return { ok: true, overview: this.list() };
  }

  async setToken(name: unknown, rawToken: unknown): Promise<McpActionResult> {
    if (typeof name !== "string" || !name.trim()) {
      return { ok: false, error: "Invalid server name", overview: this.list() };
    }
    const checked = cleanToken(rawToken);
    if (!checked.ok) return { ok: false, error: checked.error, overview: this.list() };
    const saved = await this.mutateConfig({
      op: "set-headers",
      name,
      headers: { Authorization: `Bearer ${checked.token}` },
    });
    if (!saved.ok) return { ok: false, error: saved.error, overview: this.list() };
    return { ok: true, overview: this.list() };
  }

  async test(name: unknown): Promise<McpTestResult> {
    if (typeof name !== "string" || !name.trim()) {
      return { ok: false, name: "", state: "failed", tools: 0, error: "Invalid server name" };
    }
    const home = this.homeDir();
    const cfg = loadMcpConfigs(userMcpPath(home)).find((item) => item.name === name);
    if (!cfg) {
      return { ok: false, name, state: "failed", tools: 0, error: "Server is missing, disabled, or invalid" };
    }
    const root = this.projectRoot();
    const session = await startMcp([cfg], {
      projectRoot: root,
      confineCwd: (cwd) => jailMcpCwd(root, cwd),
      homeDir: home,
    });
    try {
      const report = session.servers.find((item) => item.name === cfg.name);
      if (!report) {
        return {
          ok: false,
          name: cfg.name,
          state: "failed",
          tools: 0,
          error: session.notes[0] ?? "Connection did not finish",
        };
      }
      if (report.state === "connected") {
        return { ok: true, name: cfg.name, state: "connected", tools: report.tools };
      }
      return {
        ok: false,
        name: cfg.name,
        state: report.state,
        tools: report.tools,
        errorCode: report.errorCode,
        error: formatMcpTestError(report.state, report.errorCode),
      };
    } finally {
      session.shutdown();
    }
  }
}
