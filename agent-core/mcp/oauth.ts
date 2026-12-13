/**
 * MCP OAuth 2.1 client (RFC 9728 + RFC 8414 + RFC 7591 + PKCE S256).
 *
 * Tokens live in ~/.selt/agent/mcp-auth.json (0o600), strictly keyed by
 * canonical resource URL (origin + pathname) so credentials cannot leak across hosts.
 */
import { createHash, randomBytes } from "node:crypto";
import { readFileSync, statSync } from "node:fs";
import { mkdir } from "node:fs/promises";
import { createServer, type IncomingMessage, type ServerResponse } from "node:http";
import { dirname } from "node:path";
import { durableAtomicWrite } from "../../shared/durable-write.ts";
import { isRecord } from "../../shared/guards.ts";
import { policyRequest } from "../main/policy-fetch.ts";
import { outboundUrlError } from "../main/url.ts";
import { MAX_MCP_JSON_BYTES, MCP_HANDSHAKE_MS, MCP_OAUTH_BODY_BYTES, MCP_PROTOCOL, canonicalMcpResourceUrl, userMcpAuthPath } from "./config.ts";
import { readCappedHttpBody } from "./http-body.ts";

const DEFAULT_OAUTH_TIMEOUT_MS = 3 * 60 * 1000;
const TOKEN_REFRESH_MARGIN_MS = 60_000;

export type McpOAuthTokenRecord = {
  serverUrl: string;
  resource?: string;
  authorizationServer: string;
  tokenEndpoint: string;
  clientId: string;
  clientSecret?: string;
  accessToken: string;
  refreshToken?: string;
  expiresAtMs?: number;
  scope?: string;
};

type McpAuthStore = Record<string, McpOAuthTokenRecord>;

const storeWriteQueues = new Map<string, Promise<void>>();
const refreshFlights = new Map<string, Promise<string | null>>();

function parseTokenRecord(key: string, raw: unknown): McpOAuthTokenRecord | null {
  if (!isRecord(raw)) return null;
  const serverUrl = canonicalMcpResourceUrl(typeof raw.serverUrl === "string" ? raw.serverUrl : key);
  if (!serverUrl || serverUrl !== key) return null;
  const authorizationServer = typeof raw.authorizationServer === "string" ? raw.authorizationServer.trim() : "";
  const tokenEndpoint = typeof raw.tokenEndpoint === "string" ? raw.tokenEndpoint.trim() : "";
  const clientId = typeof raw.clientId === "string" ? raw.clientId : "";
  const accessToken = typeof raw.accessToken === "string" ? raw.accessToken : "";
  if (!authorizationServer || !tokenEndpoint || !clientId || !accessToken) return null;
  if (outboundUrlError(authorizationServer) || outboundUrlError(tokenEndpoint)) return null;
  const rec: McpOAuthTokenRecord = {
    serverUrl,
    authorizationServer,
    tokenEndpoint,
    clientId,
    accessToken,
  };
  if (typeof raw.resource === "string" && raw.resource.trim() && !outboundUrlError(raw.resource.trim())) {
    rec.resource = raw.resource.trim();
  }
  if (typeof raw.clientSecret === "string" && raw.clientSecret) rec.clientSecret = raw.clientSecret;
  if (typeof raw.refreshToken === "string" && raw.refreshToken) rec.refreshToken = raw.refreshToken;
  if (typeof raw.expiresAtMs === "number" && Number.isFinite(raw.expiresAtMs) && raw.expiresAtMs > 0) {
    rec.expiresAtMs = raw.expiresAtMs;
  }
  if (typeof raw.scope === "string" && raw.scope.trim()) rec.scope = raw.scope.trim();
  return rec;
}

export function readMcpAuthStore(path: string): McpAuthStore {
  try {
    const info = statSync(path);
    if (!info.isFile() || info.size === 0 || info.size > MAX_MCP_JSON_BYTES) return {};
    const parsed = JSON.parse(readFileSync(path, "utf8")) as unknown;
    if (!isRecord(parsed)) return {};
    const out: McpAuthStore = {};
    for (const [key, value] of Object.entries(parsed)) {
      const rec = parseTokenRecord(key, value);
      if (rec) out[key] = rec;
    }
    return out;
  } catch {
    return {};
  }
}

export async function writeMcpAuthStore(path: string, store: McpAuthStore): Promise<void> {
  await mkdir(dirname(path), { recursive: true, mode: 0o700 });
  await durableAtomicWrite(path, `${JSON.stringify(store, null, 2)}\n`);
}

function updateMcpAuthStore(path: string, mutate: (store: McpAuthStore) => boolean): Promise<boolean> {
  const prev = storeWriteQueues.get(path) ?? Promise.resolve();
  let changed = false;
  const next = prev.catch(() => {}).then(async () => {
    const store = readMcpAuthStore(path);
    changed = mutate(store);
    if (changed) await writeMcpAuthStore(path, store);
  });
  storeWriteQueues.set(path, next);
  return next.finally(() => {
    if (storeWriteQueues.get(path) === next) storeWriteQueues.delete(path);
  }).then(() => changed);
}

/** Canonical server URLs currently holding a stored OAuth token. No secrets are returned. */
export function mcpOAuthResourceUrls(home: string): Set<string> {
  const store = readMcpAuthStore(userMcpAuthPath(home));
  return new Set(Object.keys(store));
}

export async function removeMcpOAuthToken(home: string, serverUrl: string): Promise<boolean> {
  const key = canonicalMcpResourceUrl(serverUrl);
  if (!key) return false;
  return updateMcpAuthStore(userMcpAuthPath(home), (store) => {
    if (!(key in store)) return false;
    delete store[key];
    return true;
  });
}

export function parseWwwAuthenticate(header: string | null): { resourceMetadata?: string; scope?: string } {
  if (!header) return {};
  const out: { resourceMetadata?: string; scope?: string } = {};
  const rmMatch = /\bresource_metadata="([^"\\]*(?:\\.[^"\\]*)*)"/i.exec(header);
  if (rmMatch?.[1]) out.resourceMetadata = rmMatch[1].replace(/\\(.)/g, "$1").trim();
  const scopeMatch = /\bscope="([^"\\]*(?:\\.[^"\\]*)*)"/i.exec(header);
  if (scopeMatch?.[1]) out.scope = scopeMatch[1].replace(/\\(.)/g, "$1").trim();
  return out;
}

function mergeSignal(outer?: AbortSignal, timeoutMs = MCP_HANDSHAKE_MS): AbortSignal {
  const timer = AbortSignal.timeout(timeoutMs);
  return outer ? AbortSignal.any([outer, timer]) : timer;
}

async function fetchJsonChecked(
  url: string,
  init: { method: "GET" | "POST"; headers?: Record<string, string>; body?: string; label: string; signal?: AbortSignal },
): Promise<{ status: number; json: Record<string, unknown> | null }> {
  const err = outboundUrlError(url);
  if (err) throw new Error(err);
  const res = await policyRequest({
    url,
    method: init.method,
    headers: { accept: "application/json", ...(init.headers ?? {}) },
    body: init.body,
    signal: mergeSignal(init.signal),
  });
  const text = await readCappedHttpBody(res, MCP_OAUTH_BODY_BYTES, init.label);
  if (res.status < 200 || res.status >= 300) return { status: res.status, json: null };
  try {
    const parsed = JSON.parse(text) as unknown;
    return { status: res.status, json: isRecord(parsed) ? parsed : null };
  } catch {
    return { status: res.status, json: null };
  }
}

async function probeChallengeHeader(serverUrl: string, signal?: AbortSignal): Promise<string | null> {
  if (outboundUrlError(serverUrl)) return null;
  try {
    const res = await policyRequest({
      url: serverUrl,
      method: "POST",
      headers: {
        "content-type": "application/json",
        accept: "application/json, text/event-stream",
      },
      body: JSON.stringify({
        jsonrpc: "2.0",
        id: 1,
        method: "initialize",
        params: {
          protocolVersion: MCP_PROTOCOL,
          capabilities: {},
          clientInfo: { name: "selt-agent-core", version: "1" },
        },
      }),
      signal: mergeSignal(signal),
    });
    const header = res.headers.get("www-authenticate");
    res.cancel();
    return res.status === 401 ? header : null;
  } catch {
    return null;
  }
}

type ProtectedResourceInfo = {
  authorizationServer: string;
  resource: string;
  scope?: string;
};

async function discoverProtectedResource(
  serverUrl: string,
  canonicalUrl: string,
  signal?: AbortSignal,
): Promise<ProtectedResourceInfo> {
  const parsed = new URL(canonicalUrl);
  const challenge = parseWwwAuthenticate(await probeChallengeHeader(serverUrl, signal));
  const candidates: string[] = [];
  if (challenge.resourceMetadata && !outboundUrlError(challenge.resourceMetadata)) {
    candidates.push(challenge.resourceMetadata);
  }
  const pathSuffix = parsed.pathname && parsed.pathname !== "/" ? parsed.pathname : "";
  if (pathSuffix) candidates.push(`${parsed.origin}/.well-known/oauth-protected-resource${pathSuffix}`);
  candidates.push(`${parsed.origin}/.well-known/oauth-protected-resource`);

  for (const candidate of candidates) {
    try {
      const res = await fetchJsonChecked(candidate, { method: "GET", label: "oauth-protected-resource", signal });
      if (!res.json) continue;
      const servers = Array.isArray(res.json.authorization_servers) ? res.json.authorization_servers : [];
      const firstValid = servers.find((s): s is string => typeof s === "string" && !outboundUrlError(s));
      if (!firstValid) continue;
      const scopes = Array.isArray(res.json.scopes_supported)
        ? res.json.scopes_supported.filter((s): s is string => typeof s === "string" && Boolean(s.trim())).join(" ")
        : undefined;
      const resource = typeof res.json.resource === "string" && !outboundUrlError(res.json.resource.trim())
        ? res.json.resource.trim()
        : canonicalUrl;
      return {
        authorizationServer: firstValid.replace(/\/+$/, ""),
        resource,
        scope: challenge.scope || scopes || undefined,
      };
    } catch {
      /* try next discovery path */
    }
  }
  return {
    authorizationServer: parsed.origin,
    resource: canonicalUrl,
    ...(challenge.scope ? { scope: challenge.scope } : {}),
  };
}

type AuthorizationServerMetadata = {
  authorizationEndpoint: string;
  tokenEndpoint: string;
  registrationEndpoint?: string;
  supportsOfflineAccess?: boolean;
};

async function discoverAuthorizationServer(
  asUrl: string,
  signal?: AbortSignal,
): Promise<AuthorizationServerMetadata> {
  const parsed = new URL(asUrl);
  const pathSuffix = parsed.pathname && parsed.pathname !== "/" ? parsed.pathname.replace(/\/+$/, "") : "";
  const candidates = pathSuffix
    ? [
        `${parsed.origin}/.well-known/oauth-authorization-server${pathSuffix}`,
        `${parsed.origin}/.well-known/openid-configuration${pathSuffix}`,
        `${parsed.origin}/.well-known/oauth-authorization-server`,
        `${parsed.origin}/.well-known/openid-configuration`,
      ]
    : [
        `${parsed.origin}/.well-known/oauth-authorization-server`,
        `${parsed.origin}/.well-known/openid-configuration`,
      ];

  for (const candidate of candidates) {
    try {
      const res = await fetchJsonChecked(candidate, { method: "GET", label: "oauth-as-metadata", signal });
      if (!res.json) continue;
      const authEp = typeof res.json.authorization_endpoint === "string" ? res.json.authorization_endpoint.trim() : "";
      const tokenEp = typeof res.json.token_endpoint === "string" ? res.json.token_endpoint.trim() : "";
      if (!authEp || !tokenEp) continue;
      if (outboundUrlError(authEp) || outboundUrlError(tokenEp)) continue;
      const methods = res.json.code_challenge_methods_supported;
      if (Array.isArray(methods) && methods.length > 0 && !methods.includes("S256")) {
        throw new Error("authorization server does not support PKCE S256");
      }
      const regEpRaw = typeof res.json.registration_endpoint === "string" ? res.json.registration_endpoint.trim() : "";
      const registrationEndpoint = regEpRaw && !outboundUrlError(regEpRaw) ? regEpRaw : undefined;
      const scopesSupported = Array.isArray(res.json.scopes_supported) ? res.json.scopes_supported : null;
      const grantsSupported = Array.isArray(res.json.grant_types_supported) ? res.json.grant_types_supported : null;
      const supportsOfflineAccess = Boolean(
        scopesSupported?.includes("offline_access")
        && (!grantsSupported || grantsSupported.includes("refresh_token")),
      );
      return {
        authorizationEndpoint: authEp,
        tokenEndpoint: tokenEp,
        registrationEndpoint,
        ...(supportsOfflineAccess ? { supportsOfflineAccess: true } : {}),
      };
    } catch (err) {
      if (err instanceof Error && err.message.includes("PKCE S256")) throw err;
    }
  }
  throw new Error("could not discover MCP OAuth authorization server metadata");
}

function pkcePair(): { verifier: string; challenge: string; state: string } {
  const verifier = randomBytes(32).toString("base64url");
  const challenge = createHash("sha256").update(verifier).digest("base64url");
  const state = randomBytes(16).toString("hex");
  return { verifier, challenge, state };
}

async function startLoopbackCallback(
  expectedState: string,
  timeoutMs: number,
  signal?: AbortSignal,
): Promise<{
  redirectUri: string;
  waitForCode: Promise<{ code: string } | { error: string }>;
  close: () => void;
}> {
  let resolveCode!: (value: { code: string } | { error: string }) => void;
  let settled = false;
  let timer: ReturnType<typeof setTimeout> | null = null;

  const waitForCode = new Promise<{ code: string } | { error: string }>((resolve) => {
    resolveCode = resolve;
  });

  const server = createServer((req: IncomingMessage, res: ServerResponse) => {
    const url = new URL(req.url ?? "/", "http://127.0.0.1");
    if (url.pathname !== "/callback") {
      res.statusCode = 404;
      res.end();
      return;
    }
    const err = url.searchParams.get("error");
    const state = url.searchParams.get("state");
    const code = url.searchParams.get("code");
    res.setHeader("content-type", "text/html; charset=utf-8");
    if (err) {
      const cancelled = err === "access_denied" || err === "user_cancelled" || err === "login_cancelled";
      res.end(cancelled ? "<p>Sign-in cancelled. You can close this tab.</p>" : "<p>Sign-in failed. You can close this tab.</p>");
      finish({ error: cancelled ? "login cancelled" : `login failed: ${err}` });
      return;
    }
    if (!state || state !== expectedState) {
      res.end("<p>Sign-in failed (state mismatch). You can close this tab.</p>");
      finish({ error: "login failed: state mismatch" });
      return;
    }
    if (!code) {
      res.end("<p>Sign-in failed (missing code). You can close this tab.</p>");
      finish({ error: "login failed: missing code" });
      return;
    }
    res.end("<p>Selt connected to MCP server. You can close this tab.</p>");
    finish({ code });
  });

  const close = (): void => {
    if (timer) {
      clearTimeout(timer);
      timer = null;
    }
    signal?.removeEventListener("abort", onAbort);
    try {
      server.closeAllConnections?.();
      server.close();
    } catch {
      /* ignore close errors */
    }
  };

  const finish = (result: { code: string } | { error: string }): void => {
    if (settled) return;
    settled = true;
    close();
    resolveCode(result);
  };

  const onAbort = (): void => finish({ error: "login cancelled" });
  signal?.addEventListener("abort", onAbort, { once: true });
  if (signal?.aborted) {
    onAbort();
    return { redirectUri: "http://127.0.0.1/callback", waitForCode, close };
  }

  await new Promise<void>((resolve, reject) => {
    server.once("error", (err) => reject(err));
    server.listen(0, "127.0.0.1", () => resolve());
  }).catch((err: unknown) => {
    close();
    throw err;
  });
  server.unref?.();

  const addr = server.address();
  if (!addr || typeof addr === "string") {
    close();
    throw new Error("could not bind OAuth loopback callback port");
  }
  timer = setTimeout(() => finish({ error: "OAuth sign-in timed out" }), timeoutMs);
  timer.unref?.();

  return {
    redirectUri: `http://127.0.0.1:${addr.port}/callback`,
    waitForCode,
    close,
  };
}

async function registerDynamicClient(
  registrationEndpoint: string,
  redirectUri: string,
  signal?: AbortSignal,
): Promise<{ clientId: string; clientSecret?: string }> {
  const res = await fetchJsonChecked(registrationEndpoint, {
    method: "POST",
    headers: { "content-type": "application/json" },
    body: JSON.stringify({
      client_name: "Selt",
      redirect_uris: [redirectUri],
      grant_types: ["authorization_code", "refresh_token"],
      response_types: ["code"],
      token_endpoint_auth_method: "none",
    }),
    label: "oauth-dcr",
    signal,
  });
  const clientId = typeof res.json?.client_id === "string" ? res.json.client_id.trim() : "";
  if (!clientId) throw new Error("dynamic OAuth client registration failed");
  const clientSecret = typeof res.json?.client_secret === "string" && res.json.client_secret ? res.json.client_secret : undefined;
  return { clientId, ...(clientSecret ? { clientSecret } : {}) };
}

async function postTokenForm(
  tokenEndpoint: string,
  params: Record<string, string>,
  signal?: AbortSignal,
): Promise<{ accessToken: string; refreshToken?: string; expiresAtMs?: number; scope?: string }> {
  const body = new URLSearchParams(params).toString();
  const res = await fetchJsonChecked(tokenEndpoint, {
    method: "POST",
    headers: { "content-type": "application/x-www-form-urlencoded" },
    body,
    label: "oauth-token",
    signal,
  });
  const accessToken = typeof res.json?.access_token === "string" ? res.json.access_token : "";
  if (!accessToken) throw new Error(`OAuth token endpoint failed (HTTP ${res.status})`);
  const refreshToken = typeof res.json?.refresh_token === "string" && res.json.refresh_token ? res.json.refresh_token : undefined;
  const expiresIn = typeof res.json?.expires_in === "number" && Number.isFinite(res.json.expires_in) && res.json.expires_in > 0
    ? res.json.expires_in
    : null;
  const expiresAtMs = expiresIn !== null ? Date.now() + expiresIn * 1000 : undefined;
  const scope = typeof res.json?.scope === "string" && res.json.scope.trim() ? res.json.scope.trim() : undefined;
  return {
    accessToken,
    ...(refreshToken ? { refreshToken } : {}),
    ...(expiresAtMs ? { expiresAtMs } : {}),
    ...(scope ? { scope } : {}),
  };
}

export async function authenticateMcpServer(opts: {
  homeDir: string;
  serverUrl: string;
  openUrl: (url: string) => void | Promise<void>;
  signal?: AbortSignal;
  timeoutMs?: number;
}): Promise<{ ok: true } | { ok: false; error: string }> {
  const canonicalUrl = canonicalMcpResourceUrl(opts.serverUrl);
  if (!canonicalUrl) return { ok: false, error: "invalid MCP HTTPS URL" };

  let callbackClose: (() => void) | null = null;
  try {
    const resourceInfo = await discoverProtectedResource(opts.serverUrl, canonicalUrl, opts.signal);
    const asMeta = await discoverAuthorizationServer(resourceInfo.authorizationServer, opts.signal);
    if (!asMeta.registrationEndpoint) {
      return {
        ok: false,
        error: "server does not support dynamic OAuth registration; configure a Bearer token instead",
      };
    }

    const { verifier, challenge, state } = pkcePair();
    const timeoutMs = opts.timeoutMs ?? DEFAULT_OAUTH_TIMEOUT_MS;
    const callback = await startLoopbackCallback(state, timeoutMs, opts.signal);
    callbackClose = callback.close;

    const scopeTokens = (resourceInfo.scope ?? "").split(/\s+/).filter(Boolean);
    if (asMeta.supportsOfflineAccess && !scopeTokens.includes("offline_access")) {
      scopeTokens.push("offline_access");
    }
    const requestedScope = scopeTokens.length > 0 ? scopeTokens.join(" ") : undefined;

    const registered = await registerDynamicClient(asMeta.registrationEndpoint, callback.redirectUri, opts.signal);
    const authUrl = new URL(asMeta.authorizationEndpoint);
    authUrl.searchParams.set("response_type", "code");
    authUrl.searchParams.set("client_id", registered.clientId);
    authUrl.searchParams.set("redirect_uri", callback.redirectUri);
    authUrl.searchParams.set("code_challenge", challenge);
    authUrl.searchParams.set("code_challenge_method", "S256");
    authUrl.searchParams.set("state", state);
    authUrl.searchParams.set("resource", resourceInfo.resource);
    if (requestedScope) authUrl.searchParams.set("scope", requestedScope);

    const authUrlStr = authUrl.toString();
    const authUrlErr = outboundUrlError(authUrlStr);
    if (authUrlErr) {
      callbackClose();
      return { ok: false, error: authUrlErr };
    }

    await opts.openUrl(authUrlStr);
    const callbackResult = await callback.waitForCode;
    callbackClose = null;
    if ("error" in callbackResult) return { ok: false, error: callbackResult.error };

    const tokenParams: Record<string, string> = {
      grant_type: "authorization_code",
      code: callbackResult.code,
      redirect_uri: callback.redirectUri,
      client_id: registered.clientId,
      code_verifier: verifier,
      resource: resourceInfo.resource,
    };
    if (registered.clientSecret) tokenParams.client_secret = registered.clientSecret;

    const exchanged = await postTokenForm(asMeta.tokenEndpoint, tokenParams, opts.signal);
    const record: McpOAuthTokenRecord = {
      serverUrl: canonicalUrl,
      ...(resourceInfo.resource !== canonicalUrl ? { resource: resourceInfo.resource } : {}),
      authorizationServer: resourceInfo.authorizationServer,
      tokenEndpoint: asMeta.tokenEndpoint,
      clientId: registered.clientId,
      ...(registered.clientSecret ? { clientSecret: registered.clientSecret } : {}),
      accessToken: exchanged.accessToken,
      ...(exchanged.refreshToken ? { refreshToken: exchanged.refreshToken } : {}),
      ...(exchanged.expiresAtMs ? { expiresAtMs: exchanged.expiresAtMs } : {}),
      ...(exchanged.scope ? { scope: exchanged.scope } : requestedScope ? { scope: requestedScope } : {}),
    };
    await updateMcpAuthStore(userMcpAuthPath(opts.homeDir), (store) => {
      store[canonicalUrl] = record;
      return true;
    });
    return { ok: true };
  } catch (err) {
    callbackClose?.();
    return { ok: false, error: err instanceof Error ? err.message : String(err) };
  }
}

export async function mcpOAuthTokenForRequest(
  homeDir: string,
  serverUrl: string,
  opts?: { forceRefresh?: boolean; signal?: AbortSignal },
): Promise<string | null> {
  const key = canonicalMcpResourceUrl(serverUrl);
  if (!key) return null;
  const authPath = userMcpAuthPath(homeDir);
  const store = readMcpAuthStore(authPath);
  const record = store[key];
  if (!record) return null;

  const isExpired = typeof record.expiresAtMs === "number" && Date.now() + TOKEN_REFRESH_MARGIN_MS >= record.expiresAtMs;
  if (!opts?.forceRefresh && !isExpired) return record.accessToken;
  if (!record.refreshToken) return null;

  const flightKey = `${authPath}\0${key}`;
  const existingFlight = refreshFlights.get(flightKey);
  if (existingFlight) return existingFlight;

  let flight!: Promise<string | null>;
  flight = (async (): Promise<string | null> => {
    try {
      const params: Record<string, string> = {
        grant_type: "refresh_token",
        refresh_token: record.refreshToken!,
        client_id: record.clientId,
        resource: record.resource ?? key,
      };
      if (record.clientSecret) params.client_secret = record.clientSecret;
      const refreshed = await postTokenForm(record.tokenEndpoint, params, opts?.signal);
      const updated: McpOAuthTokenRecord = {
        ...record,
        accessToken: refreshed.accessToken,
        refreshToken: refreshed.refreshToken ?? record.refreshToken,
        ...(refreshed.expiresAtMs ? { expiresAtMs: refreshed.expiresAtMs } : {}),
        ...(refreshed.scope ? { scope: refreshed.scope } : {}),
      };
      await updateMcpAuthStore(authPath, (latest) => {
        // Respect a concurrent logout or re-auth that replaced this record.
        if (latest[key]?.accessToken !== record.accessToken) return false;
        latest[key] = updated;
        return true;
      });
      return updated.accessToken;
    } catch {
      return null;
    }
  })().finally(() => {
    if (refreshFlights.get(flightKey) === flight) refreshFlights.delete(flightKey);
  });
  refreshFlights.set(flightKey, flight);
  return flight;
}
