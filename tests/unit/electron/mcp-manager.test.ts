import { mkdtempSync, readFileSync, rmSync } from "node:fs";
import { createServer } from "node:http";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { afterEach, describe, expect, it } from "vitest";
import { canonicalMcpResourceUrl, userMcpAuthPath, userMcpPath, writeMcpAuthStore } from "../../../agent-core/mcp.ts";
import { McpManager } from "../../../electron/mcp-manager.ts";

const roots: string[] = [];
afterEach(() => {
  for (const root of roots.splice(0)) rmSync(root, { recursive: true, force: true });
});

function setupManager(opts?: { resolveGhToken?: () => Promise<string | null>; env?: NodeJS.ProcessEnv }) {
  const home = mkdtempSync(join(tmpdir(), "selt-mcp-manager-"));
  roots.push(home);
  const opened: string[] = [];
  const manager = new McpManager({
    homeDir: () => home,
    projectRoot: () => home,
    openExternal: async (url) => { opened.push(url); },
    ...(opts?.resolveGhToken ? { resolveGhToken: opts.resolveGhToken } : {}),
    ...(opts?.env ? { env: opts.env } : {}),
  });
  return { home, manager, opened };
}

describe("Electron McpManager IPC contract", () => {
  it("lists presets, adds presets with token without exposing secrets, toggles, updates token, and cleans OAuth tokens on remove", async () => {
    const { home, manager } = setupManager();

    const initial = manager.list();
    expect(initial.ok).toBe(true);
    expect(initial.presets.map((p) => p.id)).toEqual(["railway", "vercel", "cloudflare", "stripe", "github", "supabase"]);
    expect(initial.servers).toEqual([]);

    // Vercel is OAuth-only: reject token mode cleanly.
    const vercelToken = await manager.addPreset("vercel", { authMode: "token", token: "tok" });
    expect(vercelToken.ok).toBe(false);
    expect(vercelToken.error).toContain("OAuth");

    // Stripe accepts token mode and never exposes the token back in overview JSON.
    const addedStripe = await manager.addPreset("stripe", { authMode: "token", token: "rk_secret_value" });
    expect(addedStripe.ok).toBe(true);
    expect(addedStripe.overview?.servers[0]).toMatchObject({
      name: "stripe",
      transport: "http",
      auth: "header",
      target: "mcp.stripe.com",
      disabled: false,
    });
    expect(JSON.stringify(addedStripe)).not.toContain("rk_secret_value");
    expect(readFileSync(userMcpPath(home), "utf8")).toContain("Bearer rk_secret_value");

    // Disable -> Enable -> Set new token.
    expect((await manager.toggle("stripe", false)).overview?.servers[0]?.disabled).toBe(true);
    expect((await manager.toggle("stripe", true)).overview?.servers[0]?.disabled).toBe(false);
    const updated = await manager.setToken("stripe", "rk_new_secret");
    expect(updated.ok).toBe(true);
    expect(JSON.stringify(updated)).not.toContain("rk_new_secret");
    expect(readFileSync(userMcpPath(home), "utf8")).toContain("Bearer rk_new_secret");

    // Removing a server with an OAuth record clears the stored token when no other entry references it.
    const custom = await manager.addCustom({
      mode: "http",
      name: "custom-oauth",
      url: "https://mcp.vercel.com",
      authMode: "none",
    });
    expect(custom.ok).toBe(true);
    const canonVercel = canonicalMcpResourceUrl("https://mcp.vercel.com")!;
    await writeMcpAuthStore(userMcpAuthPath(home), {
      [canonVercel]: {
        serverUrl: canonVercel,
        authorizationServer: "https://vercel.com",
        tokenEndpoint: "https://vercel.com/oauth/token",
        clientId: "cid",
        accessToken: "oauth-secret-tok",
      },
    });
    expect(manager.list().servers.find((s) => s.name === "custom-oauth")?.auth).toBe("oauth");
    expect(JSON.stringify(manager.list())).not.toContain("oauth-secret-tok");

    await manager.remove("custom-oauth");
    expect(readFileSync(userMcpAuthPath(home), "utf8")).not.toContain("oauth-secret-tok");
  });

  it("validates custom stdio env and rejects malformed renderer arguments", async () => {
    const { home, manager } = setupManager();

    expect((await manager.addCustom({ mode: "http", name: "bad", url: "http://insecure.example.com" })).ok).toBe(false);
    expect((await manager.addCustom({ mode: "stdio", name: "pg", command: "npx", args: ["-y", "@modelcontextprotocol/server-postgres"], env: { BAD_KEY: 123 } as unknown as Record<string, string> })).ok).toBe(false);

    const ok = await manager.addCustom({
      mode: "stdio",
      name: "pg",
      command: "npx",
      args: ["-y", "@modelcontextprotocol/server-postgres", "postgresql://localhost/db"],
      env: { PGPASSWORD: "secret-password" },
    });
    expect(ok.ok).toBe(true);
    expect(ok.overview?.servers[0]).toMatchObject({ name: "pg", transport: "stdio", auth: "env", target: "npx" });
    expect(JSON.stringify(ok)).not.toContain("secret-password");
    expect(readFileSync(userMcpPath(home), "utf8")).toContain("PGPASSWORD");
  });

  it("formats MCP_RESPONSE_TOO_LARGE cleanly in McpManager.test()", async () => {
    const originalTestFlag = process.env.SELT_CORE_TEST;
    process.env.SELT_CORE_TEST = "1";
    const { manager } = setupManager();
    const server = createServer((req, res) => {
      let raw = "";
      req.on("data", (chunk) => { raw += chunk; });
      req.on("end", () => {
        const request = JSON.parse(raw || "{}");
        if (request.method === "tools/list") {
          const big = "y".repeat(4 * 1024 * 1024 + 512);
          res.writeHead(200, { "content-type": "application/json", "content-length": String(Buffer.byteLength(big)) });
          res.end(big);
          return;
        }
        res.writeHead(200, { "content-type": "application/json" });
        res.end(JSON.stringify({ jsonrpc: "2.0", id: request.id, result: { protocolVersion: "2024-11-05", capabilities: {} } }));
      });
    });
    await new Promise<void>((resolve) => server.listen(0, "127.0.0.1", resolve));
    try {
      const address = server.address();
      if (!address || typeof address === "string") throw new Error("loopback server did not bind");
      const added = await manager.addCustom({
        mode: "http",
        name: "oversized",
        url: `http://127.0.0.1:${address.port}/mcp`,
        authMode: "none",
      });
      expect(added.ok).toBe(true);
      const tested = await manager.test("oversized");
      expect(tested).toEqual({
        ok: false,
        name: "oversized",
        state: "failed",
        tools: 0,
        errorCode: "MCP_RESPONSE_TOO_LARGE",
        error: "Server response exceeded 4 MB limit",
      });
    } finally {
      server.close();
      if (originalTestFlag === undefined) delete process.env.SELT_CORE_TEST;
      else process.env.SELT_CORE_TEST = originalTestFlag;
    }
  });

  it("enforces bearer auth for github preset and supports 1-click gh CLI import + recovery", async () => {
    const missingGh = setupManager({ resolveGhToken: async () => null, env: {} });
    const rejectedOAuth = await missingGh.manager.addPreset("github", { authMode: "oauth" });
    expect(rejectedOAuth.ok).toBe(false);
    expect(rejectedOAuth.error).toContain("Personal Access Token");
    expect(missingGh.manager.list().servers).toEqual([]);

    const noGhToken = await missingGh.manager.addPreset("github", { authMode: "gh" });
    expect(noGhToken.ok).toBe(false);
    expect(noGhToken.error).toContain("gh auth login");

    const withGh = setupManager({ resolveGhToken: async () => "gho_from_cli_secret", env: {} });
    const addedGh = await withGh.manager.addPreset("github", { authMode: "gh" });
    expect(addedGh.ok).toBe(true);
    expect(addedGh.overview?.servers[0]).toMatchObject({
      name: "github",
      transport: "http",
      auth: "header",
      target: "api.githubcopilot.com",
    });
    expect(JSON.stringify(addedGh)).not.toContain("gho_from_cli_secret");
    expect(readFileSync(userMcpPath(withGh.home), "utf8")).toContain("Bearer gho_from_cli_secret");

    // Existing unauthenticated github entry (e.g. from an earlier failed OAuth attempt) is updated in place.
    const recovery = setupManager({ resolveGhToken: async () => "gho_recovered_secret", env: {} });
    const stale = await recovery.manager.addCustom({
      mode: "http",
      name: "github",
      url: "https://api.githubcopilot.com/mcp/",
      authMode: "none",
    });
    expect(stale.ok).toBe(true);
    expect(recovery.manager.list().servers[0]?.auth).toBe("none");
    const recovered = await recovery.manager.addPreset("github", { authMode: "gh" });
    expect(recovered.ok).toBe(true);
    expect(recovered.overview?.servers[0]?.auth).toBe("header");
    expect(JSON.stringify(recovered)).not.toContain("gho_recovered_secret");
    expect(readFileSync(userMcpPath(recovery.home), "utf8")).toContain("Bearer gho_recovered_secret");

    // Direct token mode works without exposing the secret.
    const tokenOnly = setupManager({ env: {} });
    const addedToken = await tokenOnly.manager.addPreset("github", { authMode: "token", token: "ghp_secret" });
    expect(addedToken.ok).toBe(true);
    expect(addedToken.overview?.servers[0]?.auth).toBe("header");
    expect(JSON.stringify(addedToken)).not.toContain("ghp_secret");
    expect(readFileSync(userMcpPath(tokenOnly.home), "utf8")).toContain("Bearer ghp_secret");
  });
});
