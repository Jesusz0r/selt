import { mkdtempSync, readFileSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { afterEach, describe, expect, it } from "vitest";
import {
  MCP_CATALOG,
  canonicalMcpResourceUrl,
  editMcpConfig,
  formatMcpPresets,
  formatMcpStatus,
  inspectMcpConfig,
  mcpServersNamedIn,
  parseMcpSlash,
  readMcpConfigFile,
  writeMcpConfigFile,
  type McpConfigEdit,
} from "../../../agent-core/mcp.ts";

const roots: string[] = [];
afterEach(() => {
  for (const root of roots.splice(0)) rmSync(root, { recursive: true, force: true });
});

describe("/mcp config", () => {
  it("lists auth posture without secrets and marks a 401 as needing authentication", () => {
    const text = formatMcpStatus(inspectMcpConfig({
      mcpServers: {
        docs: { type: "http", url: "https://example.com/mcp?token=secret", headers: { Authorization: "Bearer secret" } },
        local: { command: "npx", args: ["-y", "secret-server"], env: { TOKEN: "secret" } },
        off: { command: "npx", disabled: true },
      },
    }), [
      { name: "docs", state: "needs-authentication", tools: 0, errorCode: "HTTP_401" },
      { name: "local", state: "connected", tools: 2 },
    ]);
    expect(text).toContain("docs  needs authentication (run /mcp auth docs)  http example.com  auth header");
    expect(text).toContain("local  connected  stdio npx  2 tools  auth env");
    expect(text).toContain("off  disabled  stdio npx  auth none");
    expect(text).not.toContain("secret");
    expect(text).not.toContain("Bearer");
    expect(text).not.toContain("No OAuth login");
    expect(text).toContain("names a server");
  });

  it("connects only servers the prompt names", () => {
    expect(mcpServersNamedIn("do something on vercel, then check inngest", ["vercel", "inngest", "blender"])).toEqual(["vercel", "inngest"]);
    expect(mcpServersNamedIn("investigation notes", ["inngest"])).toEqual([]);
    expect(mcpServersNamedIn("use ai", ["ai"])).toEqual([]);
  });

  it("matches complete names with punctuation, preserving configured spelling and order", () => {
    expect(mcpServersNamedIn("Use BLENDER-MCP, github_tools and docs.api.", ["docs.api", "github_tools", "Blender-MCP"])).toEqual([
      "docs.api", "github_tools", "Blender-MCP",
    ]);
    expect(mcpServersNamedIn("¿Tenemos acceso a vercel? ¡Revisa github!", ["github", "vercel"])).toEqual([
      "github", "vercel",
    ]);
  });

  it.each([
    ["blender-mcp", ["blender", "mcp", "blender-mcp"]],
    ["github_tools", ["github", "tools", "github_tools"]],
    ["docs.api", ["docs", "api", "docs.api"]],
  ])("does not connect pieces of %s, even if the full name is not configured", (name, names) => {
    expect(mcpServersNamedIn(`use ${name}`, names)).toEqual([name]);
    expect(mcpServersNamedIn(`use ${name}`, names.filter(candidate => candidate !== name))).toEqual([]);
  });

  it.each(["prefixdocs.api", "docs.api.extra", "docs.api_suffix", "blender-mcp-extra", "xgithub_tools", "github_tools2"])(
    "does not match names embedded in %s", text => {
      expect(mcpServersNamedIn(`use ${text}`, ["docs.api", "blender-mcp", "github_tools"])).toEqual([]);
    },
  );

  
  
  it.each(["docs+api", "docs*api", "docs?api", "docs[api]", "docs(api)", "docs{api}", "docs|api", "docs^api", "docs$api", "docs\\api"])(
    "treats configured name %s literally, rather than as a regular expression", name => {
      expect(mcpServersNamedIn(`use "${name}"`, ["docs", "api", name])).toEqual([name]);
      expect(mcpServersNamedIn("use docsXapi or docsapi", [name])).toEqual([]);
    },
  );

  it.each(["docs+api", "docs*api", "docs?api", "docs[api]", "docs(api)", "docs{api}", "docs|api", "docs^api", "docs$api", "docs\\api"])(
    "does not select shorter pieces of an embedded or extended %s", name => {
      expect(mcpServersNamedIn(`use ${name}-extra`, ["docs", "api", name])).toEqual([]);
      expect(mcpServersNamedIn(`use x${name}`, ["docs", "api", name])).toEqual([]);
    },
  );

  
  
  
  
  it("parses presets, auth, logout, add, remove, and reconnect without treating server flags as its own", () => {
    expect(parseMcpSlash("/mcp")).toEqual({ action: "list" });
    expect(parseMcpSlash("/mcp presets")).toEqual({ action: "presets" });
    expect(parseMcpSlash("/mcp catalog")).toEqual({ action: "presets" });
    expect(parseMcpSlash("/mcp reconnect")).toEqual({ action: "reconnect" });
    expect(parseMcpSlash("/mcp auth vercel")).toEqual({ action: "auth", name: "vercel" });
    expect(parseMcpSlash("/mcp logout vercel")).toEqual({ action: "logout", name: "vercel" });
    expect(parseMcpSlash("/mcp add vercel")).toEqual({ action: "add-preset", presetId: "vercel" });
    expect(parseMcpSlash("/mcp add stripe --token rk_test_123")).toEqual({
      action: "add-preset",
      presetId: "stripe",
      token: "rk_test_123",
    });
    expect(parseMcpSlash("/mcp add stripe --token=rk_test_123")).toEqual({
      action: "add-preset",
      presetId: "stripe",
      token: "rk_test_123",
    });
    expect(parseMcpSlash("/mcp add unknown-preset")).toHaveProperty("error");
    expect(parseMcpSlash("/mcp add http docs https://example.com/mcp")).toEqual({
      action: "edit",
      edit: { op: "add-http", name: "docs", url: "https://example.com/mcp" },
    });
    expect(parseMcpSlash("/mcp add http docs https://example.com/mcp --token tok-1")).toEqual({
      action: "edit",
      edit: { op: "add-http", name: "docs", url: "https://example.com/mcp", headers: { Authorization: "Bearer tok-1" } },
    });
    expect(parseMcpSlash("/mcp add stdio local -- npx -y server --port 9")).toEqual({
      action: "edit",
      edit: { op: "add-stdio", name: "local", command: "npx", args: ["-y", "server", "--port", "9"] },
    });
    expect(parseMcpSlash("/mcp add stdio gh --env GITHUB_TOKEN=ghp_x -- npx -y srv")).toEqual({
      action: "edit",
      edit: { op: "add-stdio", name: "gh", command: "npx", args: ["-y", "srv"], env: { GITHUB_TOKEN: "ghp_x" } },
    });
    expect(parseMcpSlash("/mcp add stdio local npx")).toHaveProperty("error");
  });

  it("narrows the edit payload after non-edit slash actions return", () => {
    const editFromSlash = (line: string): McpConfigEdit | null => {
      const parsed = parseMcpSlash(line);
      if ("error" in parsed) return null;
      if (parsed.action !== "edit") return null;
      return parsed.edit;
    };
    expect(editFromSlash("/mcp")).toBeNull();
    expect(editFromSlash("/mcp presets")).toBeNull();
    expect(editFromSlash("/mcp reconnect")).toBeNull();
    expect(editFromSlash("/mcp add vercel")).toBeNull();
    expect(editFromSlash("/mcp auth vercel")).toBeNull();
    expect(editFromSlash("/mcp unknown")).toBeNull();
    for (const op of ["remove", "disable", "enable"] as const) {
      expect(editFromSlash(`/mcp ${op} local`)).toEqual({ op, name: "local" });
    }
    expect(editFromSlash("/mcp add stdio local -- node server.mjs")).toEqual({
      op: "add-stdio", name: "local", command: "node", args: ["server.mjs"],
    });
  });

  it("narrows the stdio payload after other config operations return", () => {
    const stdioPayload = (edit: McpConfigEdit) => {
      if (edit.op !== "add-stdio") return null;
      return { command: edit.command, args: edit.args };
    };
    const edits: McpConfigEdit[] = [
      { op: "remove", name: "local" },
      { op: "disable", name: "local" },
      { op: "enable", name: "local" },
      { op: "set-headers", name: "docs", headers: { Authorization: "Bearer x" } },
      { op: "add-http", name: "docs", url: "https://example.com/mcp" },
      { op: "add-stdio", name: "local", command: "node", args: ["server.mjs"] },
    ];
    expect(edits.map(stdioPayload)).toEqual([null, null, null, null, null, { command: "node", args: ["server.mjs"] }]);
  });

  it("formats presets inventory and supports set-headers + oauth posture without leaking tokens", () => {
    const edited = editMcpConfig(
      { mcpServers: { vercel: { type: "http", url: "https://mcp.vercel.com" } } },
      { op: "set-headers", name: "vercel", headers: { Authorization: "Bearer hidden-secret" } },
    );
    expect(edited.ok).toBe(true);
    if (!edited.ok) return;
    const oauthCanonical = canonicalMcpResourceUrl("https://mcp.stripe.com")!;
    const entries = inspectMcpConfig(edited.value, new Set([oauthCanonical]));
    expect(entries[0]).toMatchObject({ name: "vercel", auth: "header", target: "mcp.vercel.com" });
    const formatted = formatMcpPresets(entries);
    expect(formatted).toContain("railway");
    expect(formatted).toContain("vercel");
    expect(formatted).toContain("[added (header)]");
    expect(formatted).not.toContain("hidden-secret");
    const githubLine = formatted.split("\n").find((line) => line.trimStart().startsWith("github "));
    expect(githubLine).toContain("Token (--token)");
    expect(githubLine).not.toContain("OAuth 2.1");
    expect(MCP_CATALOG.map((p) => p.id)).toEqual(["railway", "vercel", "cloudflare", "stripe", "github", "supabase"]);
  });

  it("refuses a non-https URL, a ninth server, and writes a durable config", async () => {
    expect(editMcpConfig({ mcpServers: {} }, { op: "add-http", name: "web", url: "http://example.com/mcp" }).ok).toBe(false);
    const servers = Object.fromEntries(Array.from({ length: 8 }, (_, i) => [`s${i}`, { command: "npx" }]));
    expect(editMcpConfig({ mcpServers: servers }, { op: "add-stdio", name: "extra", command: "npx", args: [] }).ok).toBe(false);
    const added = editMcpConfig({ mcpServers: {} }, { op: "add-stdio", name: "local", command: "npx", args: ["-y", "srv"] });
    expect(added.ok).toBe(true);
    if (!added.ok) return;
    const root = mkdtempSync(join(tmpdir(), "mcp-command-"));
    roots.push(root);
    const path = join(root, "agent", "mcp.json");
    await writeMcpConfigFile(path, added.value);
    const read = readMcpConfigFile(path);
    expect(read.ok).toBe(true);
    if (!read.ok) return;
    expect(inspectMcpConfig(read.value).map((row) => row.name)).toEqual(["local"]);
    expect(readFileSync(path, "utf8")).toContain("\"command\": \"npx\"");
    const mode = (await import("node:fs")).statSync(path).mode & 0o777;
    expect(mode).toBe(0o600);
  });
});
