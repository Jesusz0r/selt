import { createHash } from "node:crypto";
import { mkdtempSync, readFileSync, rmSync, statSync } from "node:fs";
import { createServer, type IncomingMessage, type ServerResponse } from "node:http";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { afterEach, describe, expect, it } from "vitest";
import {
  authenticateMcpServer,
  canonicalMcpResourceUrl,
  mcpOAuthResourceUrls,
  mcpOAuthTokenForRequest,
  parseWwwAuthenticate,
  readMcpAuthStore,
  removeMcpOAuthToken,
  startMcp,
  userMcpAuthPath,
} from "../../../agent-core/mcp.ts";

// Note: parseWwwAuthenticate is internal unless exported, wait: check if exported in mcp.ts -> test via full flow + export if needed.
const roots: string[] = [];
const servers: Array<ReturnType<typeof createServer>> = [];

afterEach(async () => {
  for (const s of servers.splice(0)) {
    await new Promise<void>((resolve) => {
      s.closeAllConnections?.();
      s.close(() => resolve());
    });
  }
  for (const root of roots.splice(0)) rmSync(root, { recursive: true, force: true });
});

async function startOAuthMcpFixture() {
  let tokenVersion = 1;
  let validToken = "access-v1";
  let refreshCount = 0;
  let lastChallenge = "";
  let force401Once = false;

  const srv = createServer(async (req: IncomingMessage, res: ServerResponse) => {
    const url = new URL(req.url ?? "/", "http://127.0.0.1");
    const chunks: Buffer[] = [];
    for await (const c of req) chunks.push(Buffer.from(c as Uint8Array));
    const bodyText = Buffer.concat(chunks).toString("utf8");
    const origin = `http://127.0.0.1:${(srv.address() as { port: number }).port}`;

    if (req.method === "GET" && url.pathname === "/.well-known/oauth-protected-resource/mcp") {
      res.setHeader("content-type", "application/json");
      res.end(JSON.stringify({
        resource: `${origin}/mcp`,
        authorization_servers: [origin],
        scopes_supported: ["read", "write"],
      }));
      return;
    }

    if (req.method === "GET" && url.pathname === "/.well-known/oauth-authorization-server") {
      res.setHeader("content-type", "application/json");
      res.end(JSON.stringify({
        issuer: origin,
        authorization_endpoint: `${origin}/oauth/authorize`,
        token_endpoint: `${origin}/oauth/token`,
        registration_endpoint: `${origin}/oauth/register`,
        code_challenge_methods_supported: ["S256"],
      }));
      return;
    }

    if (req.method === "POST" && url.pathname === "/oauth/register") {
      const reg = JSON.parse(bodyText) as { redirect_uris?: string[] };
      res.statusCode = 201;
      res.setHeader("content-type", "application/json");
      res.end(JSON.stringify({
        client_id: "dyn-client-1",
        redirect_uris: reg.redirect_uris ?? [],
      }));
      return;
    }

    if (req.method === "POST" && url.pathname === "/oauth/token") {
      const form = new URLSearchParams(bodyText);
      const grant = form.get("grant_type");
      if (grant === "authorization_code") {
        const verifier = form.get("code_verifier") ?? "";
        const expected = createHash("sha256").update(verifier).digest("base64url");
        if (expected !== lastChallenge) {
          res.statusCode = 400;
          res.end(JSON.stringify({ error: "invalid_grant" }));
          return;
        }
        res.setHeader("content-type", "application/json");
        res.end(JSON.stringify({
          access_token: validToken,
          refresh_token: "refresh-v1",
          expires_in: 3600,
          scope: "read write",
        }));
        return;
      }
      if (grant === "refresh_token") {
        refreshCount += 1;
        tokenVersion += 1;
        validToken = `access-v${tokenVersion}`;
        res.setHeader("content-type", "application/json");
        res.end(JSON.stringify({
          access_token: validToken,
          refresh_token: `refresh-v${tokenVersion}`,
          expires_in: 3600,
        }));
        return;
      }
      res.statusCode = 400;
      res.end(JSON.stringify({ error: "unsupported_grant_type" }));
      return;
    }

    if (req.method === "POST" && url.pathname === "/mcp") {
      const auth = req.headers.authorization;
      if (force401Once) {
        force401Once = false;
        res.statusCode = 401;
        res.setHeader("www-authenticate", `Bearer resource_metadata="${origin}/.well-known/oauth-protected-resource/mcp"`);
        res.end(JSON.stringify({ error: "token_expired" }));
        return;
      }
      if (auth !== `Bearer ${validToken}`) {
        res.statusCode = 401;
        res.setHeader("www-authenticate", `Bearer resource_metadata="${origin}/.well-known/oauth-protected-resource/mcp", scope="read write"`);
        res.end(JSON.stringify({ error: "unauthorized" }));
        return;
      }
      const rpc = JSON.parse(bodyText) as { id?: unknown; method?: string };
      res.setHeader("content-type", "application/json");
      if (rpc.method === "initialize") {
        res.end(JSON.stringify({ jsonrpc: "2.0", id: rpc.id, result: { protocolVersion: "2024-11-05", capabilities: {} } }));
        return;
      }
      if (rpc.method === "tools/list") {
        res.end(JSON.stringify({
          jsonrpc: "2.0",
          id: rpc.id,
          result: { tools: [{ name: "deploy_status", description: "Status", inputSchema: { type: "object", properties: {} } }] },
        }));
        return;
      }
      res.end(JSON.stringify({ jsonrpc: "2.0", id: rpc.id, result: {} }));
      return;
    }

    res.statusCode = 404;
    res.end();
  });

  servers.push(srv);
  await new Promise<void>((resolve) => srv.listen(0, "127.0.0.1", () => resolve()));
  const port = (srv.address() as { port: number }).port;
  return {
    origin: `http://127.0.0.1:${port}`,
    mcpUrl: `http://127.0.0.1:${port}/mcp`,
    setLastChallenge(c: string) { lastChallenge = c; },
    getRefreshCount() { return refreshCount; },
    trigger401Once() { force401Once = true; },
  };
}

describe("MCP OAuth 2.1 (RFC 9728 + RFC 8414 + RFC 7591 + PKCE)", () => {
  it("completes discovery, DCR, PKCE browser callback, 0o600 persistence, and single-flight 401 refresh", async () => {
    process.env.SELT_CORE_TEST = "1";
    const home = mkdtempSync(join(tmpdir(), "mcp-oauth-"));
    roots.push(home);
    const fixture = await startOAuthMcpFixture();

    const result = await authenticateMcpServer({
      homeDir: home,
      serverUrl: fixture.mcpUrl,
      timeoutMs: 5_000,
      openUrl: async (authUrl) => {
        const parsed = new URL(authUrl);
        expect(parsed.searchParams.get("code_challenge_method")).toBe("S256");
        expect(parsed.searchParams.get("resource")).toBe(fixture.mcpUrl);
        expect(parsed.searchParams.get("scope")).toBe("read write");
        fixture.setLastChallenge(parsed.searchParams.get("code_challenge")!);
        const redirectUri = parsed.searchParams.get("redirect_uri")!;
        const state = parsed.searchParams.get("state")!;
        const cb = await fetch(`${redirectUri}?code=code-123&state=${encodeURIComponent(state)}`);
        expect(cb.status).toBe(200);
      },
    });
    expect(result).toEqual({ ok: true });

    const authFile = userMcpAuthPath(home);
    expect(statSync(authFile).mode & 0o777).toBe(0o600);
    const store = readMcpAuthStore(authFile);
    const canon = canonicalMcpResourceUrl(fixture.mcpUrl)!;
    expect(store[canon]?.accessToken).toBe("access-v1");
    expect(mcpOAuthResourceUrls(home).has(canon)).toBe(true);

    // Tokens stay isolated to their canonical origin+pathname.
    expect(await mcpOAuthTokenForRequest(home, "https://other.example.com/mcp")).toBeNull();

    // Verify startMcp injects Bearer token cleanly.
    const session1 = await startMcp(
      [{ name: "remote", args: [], env: {}, url: fixture.mcpUrl }],
      { projectRoot: home, confineCwd: () => home, homeDir: home },
    );
    expect(session1.servers).toEqual([{ name: "remote", state: "connected", tools: 1 }]);
    expect(session1.tools.map((t) => t.name)).toEqual(["mcp_remote_deploy_status"]);
    session1.shutdown();

    // Concurrent forced refreshes deduplicate into a single refresh_token grant.
    const [r1, r2] = await Promise.all([
      mcpOAuthTokenForRequest(home, fixture.mcpUrl, { forceRefresh: true }),
      mcpOAuthTokenForRequest(home, fixture.mcpUrl, { forceRefresh: true }),
    ]);
    expect(r1).toBe("access-v2");
    expect(r2).toBe("access-v2");
    expect(fixture.getRefreshCount()).toBe(1);

    // A 401 on initial handshake refreshes once and retries automatically.
    fixture.trigger401Once();
    const session2 = await startMcp(
      [{ name: "remote", args: [], env: {}, url: fixture.mcpUrl }],
      { projectRoot: home, confineCwd: () => home, homeDir: home },
    );
    expect(session2.servers).toEqual([{ name: "remote", state: "connected", tools: 1 }]);
    expect(fixture.getRefreshCount()).toBe(2);
    session2.shutdown();

    expect(await removeMcpOAuthToken(home, fixture.mcpUrl)).toBe(true);
    expect(readFileSync(authFile, "utf8")).not.toContain("access-v");
  });

  it("rejects mismatched OAuth callback state cleanly", async () => {
    process.env.SELT_CORE_TEST = "1";
    const home = mkdtempSync(join(tmpdir(), "mcp-oauth-state-"));
    roots.push(home);
    const fixture = await startOAuthMcpFixture();

    const result = await authenticateMcpServer({
      homeDir: home,
      serverUrl: fixture.mcpUrl,
      timeoutMs: 5_000,
      openUrl: async (authUrl) => {
        const parsed = new URL(authUrl);
        const redirectUri = parsed.searchParams.get("redirect_uri")!;
        await fetch(`${redirectUri}?code=code-123&state=wrong-state`);
      },
    });
    expect(result).toEqual({ ok: false, error: "login failed: state mismatch" });
    expect(mcpOAuthResourceUrls(home).size).toBe(0);
    expect(parseWwwAuthenticate('Bearer resource_metadata="https://example.com/.well-known/oauth-protected-resource", scope="mcp:tools"')).toEqual({
      resourceMetadata: "https://example.com/.well-known/oauth-protected-resource",
      scope: "mcp:tools",
    });
  });

  it("appends offline_access once when advertised by AS metadata alongside refresh_token grant", async () => {
    process.env.SELT_CORE_TEST = "1";
    const home = mkdtempSync(join(tmpdir(), "mcp-oauth-offline-"));
    roots.push(home);
    let prScopes = ["openid"];
    let lastChallenge = "";
    const seenScopes: Array<string | null> = [];

    const srv = createServer(async (req, res) => {
      const url = new URL(req.url ?? "/", "http://127.0.0.1");
      const chunks: Buffer[] = [];
      for await (const c of req) chunks.push(Buffer.from(c as Uint8Array));
      const bodyText = Buffer.concat(chunks).toString("utf8");
      const origin = `http://127.0.0.1:${(srv.address() as { port: number }).port}`;

      if (req.method === "GET" && url.pathname === "/.well-known/oauth-protected-resource/mcp") {
        res.setHeader("content-type", "application/json");
        res.end(JSON.stringify({
          resource: `${origin}/mcp`,
          authorization_servers: [origin],
          scopes_supported: prScopes,
        }));
        return;
      }
      if (req.method === "GET" && url.pathname === "/.well-known/oauth-authorization-server") {
        res.setHeader("content-type", "application/json");
        res.end(JSON.stringify({
          issuer: origin,
          authorization_endpoint: `${origin}/oauth/authorize`,
          token_endpoint: `${origin}/oauth/token`,
          registration_endpoint: `${origin}/oauth/register`,
          code_challenge_methods_supported: ["S256"],
          scopes_supported: ["openid", "offline_access"],
          grant_types_supported: ["authorization_code", "refresh_token"],
        }));
        return;
      }
      if (req.method === "POST" && url.pathname === "/oauth/register") {
        const reg = JSON.parse(bodyText) as { redirect_uris?: string[] };
        res.statusCode = 201;
        res.setHeader("content-type", "application/json");
        res.end(JSON.stringify({ client_id: "dyn-offline", redirect_uris: reg.redirect_uris ?? [] }));
        return;
      }
      if (req.method === "POST" && url.pathname === "/oauth/token") {
        const form = new URLSearchParams(bodyText);
        const expected = createHash("sha256").update(form.get("code_verifier") ?? "").digest("base64url");
        if (expected !== lastChallenge) {
          res.statusCode = 400;
          res.end(JSON.stringify({ error: "invalid_grant" }));
          return;
        }
        res.setHeader("content-type", "application/json");
        res.end(JSON.stringify({ access_token: "access-off", refresh_token: "refresh-off", expires_in: 3600 }));
        return;
      }
      res.statusCode = 401;
      res.setHeader("www-authenticate", `Bearer resource_metadata="${origin}/.well-known/oauth-protected-resource/mcp"`);
      res.end();
    });
    servers.push(srv);
    await new Promise<void>((resolve) => srv.listen(0, "127.0.0.1", () => resolve()));
    const port = (srv.address() as { port: number }).port;
    const mcpUrl = `http://127.0.0.1:${port}/mcp`;

    const runAuth = () => authenticateMcpServer({
      homeDir: home,
      serverUrl: mcpUrl,
      timeoutMs: 5_000,
      openUrl: async (authUrl) => {
        const parsed = new URL(authUrl);
        seenScopes.push(parsed.searchParams.get("scope"));
        lastChallenge = parsed.searchParams.get("code_challenge")!;
        await fetch(`${parsed.searchParams.get("redirect_uri")}?code=ok&state=${encodeURIComponent(parsed.searchParams.get("state")!)}`);
      },
    });

    expect(await runAuth()).toEqual({ ok: true });
    prScopes = ["openid", "offline_access"];
    expect(await runAuth()).toEqual({ ok: true });
    expect(seenScopes).toEqual(["openid offline_access", "openid offline_access"]);
    expect(readMcpAuthStore(userMcpAuthPath(home))[canonicalMcpResourceUrl(mcpUrl)!]?.scope).toBe("openid offline_access");
  });
});
