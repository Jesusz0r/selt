import { mkdtempSync, readFileSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { afterEach, describe, expect, it } from "vitest";
import { canonicalMcpResourceUrl, userMcpAuthPath, userMcpPath, writeMcpAuthStore } from "../../../agent-core/mcp.ts";
import { McpManager } from "../../../electron/mcp-manager.ts";

const roots: string[] = [];
afterEach(() => {
  for (const root of roots.splice(0)) rmSync(root, { recursive: true, force: true });
});

function setupManager() {
  const home = mkdtempSync(join(tmpdir(), "selt-mcp-manager-"));
  roots.push(home);
  const opened: string[] = [];
  const manager = new McpManager({
    homeDir: () => home,
    projectRoot: () => home,
    openExternal: async (url) => { opened.push(url); },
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
});
