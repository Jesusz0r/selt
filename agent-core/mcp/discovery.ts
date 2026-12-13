/** Deferred MCP schemas. The provider tool prefix stays fixed after connect;
 * only requested definitions enter conversation history as search results. */
import { isRecord } from "../../shared/guards.ts";
import type { McpSession } from "./client.ts";
import { mcpDiscoveryDeclared } from "../tool-eligibility.ts";
import { mcpToolDefs, type McpClientTool } from "./tools.ts";

const SEARCH_PAGE_BYTES = 63 * 1024;
const SEARCH_PAGE_TOOLS = 2;

const SEARCH_DESCRIPTION = "Find MCP tools by keywords, server name, or exact tool name. Connects a configured MCP server on demand when server is passed or query names a configured server, and returns complete input schemas for up to two matches. Pass server to inspect a specific configured server, or an empty query to browse connected tools and server connection status; pass next_offset with the same query for more. Call a discovered tool with call_mcp_tool, not its name as a standalone tool.";

const DISCOVERY_TOOLS: Array<Record<string, unknown>> = [
  {
    name: "search_mcp_tools",
    description: SEARCH_DESCRIPTION,
    input_schema: {
      type: "object", additionalProperties: false,
      properties: {
        query: { type: "string" },
        server: { type: "string", description: "Optional configured MCP server name to connect and search." },
        offset: { type: "integer" },
      },
      required: ["query"],
    },
  },
  {
    name: "call_mcp_tool",
    description: "Call a connected MCP tool using its exact name and arguments matching the input_schema returned by search_mcp_tools. Discover the schema before calling; do not guess arguments. This can perform external actions, not just reads.",
    input_schema: {
      type: "object", additionalProperties: false,
      properties: { name: { type: "string" }, arguments: { type: "object", additionalProperties: true } },
      required: ["name", "arguments"],
    },
  },
];

export interface McpDiscoveryStatus {
  configured: readonly string[];
  connected: readonly string[];
  failed?: ReadonlyArray<{ name: string; errorCode: string }>;
}

/** No catalog descriptions or schemas are included in the provider prefix. */
export function mcpClientTools(
  kernel: Array<Record<string, unknown>>,
  catalog: readonly McpClientTool[],
  configuredServers: readonly string[] = [],
): Array<Record<string, unknown>> {
  const servers = Array.from(new Set(configuredServers.map((name) => name.trim()).filter(Boolean))).sort();
  if (!mcpDiscoveryDeclared(catalog.length, servers.length)) return [...kernel];
  const declared = structuredClone(DISCOVERY_TOOLS);
  if (servers.length > 0 && declared[0]) {
    declared[0].description = `${SEARCH_DESCRIPTION} Configured servers: ${servers.join(", ")}.`;
  }
  return [...kernel, ...declared];
}

export function searchMcpTools(
  catalog: readonly McpClientTool[],
  input: unknown,
  status?: McpDiscoveryStatus,
): string {
  if (!isRecord(input) || typeof input.query !== "string" || input.query.length > 1024) {
    return "error: query must be a string of at most 1024 characters";
  }
  if (input.server !== undefined && (typeof input.server !== "string" || input.server.length > 128)) {
    return "error: server must be a string of at most 128 characters";
  }
  const offset = input.offset ?? 0;
  if (typeof offset !== "number" || !Number.isSafeInteger(offset) || offset < 0) {
    return "error: offset must be a non-negative integer";
  }
  const serverFilter = input.server?.trim().toLowerCase() || "";
  const query = input.query.trim().toLowerCase();
  const words = query.split(/\s+/).filter(Boolean);
  const scoped = serverFilter
    ? catalog.filter((tool) => tool.server.toLowerCase() === serverFilter)
    : catalog;
  const matches = scoped.map((tool, index) => {
    const name = tool.name.toLowerCase();
    const text = `${name} ${tool.server} ${tool.original} ${tool.description}`.toLowerCase();
    const score = name === query ? Number.MAX_SAFE_INTEGER : words.reduce((n, word) => n + Number(text.includes(word)), 0);
    return { tool, index, score };
  }).filter(({ score }) => !query || score > 0)
    .sort((a, b) => b.score - a.score || a.index - b.index);
  const definitions: Array<Record<string, unknown>> = [];
  let bytes = 0;
  for (const { tool } of matches.slice(offset, offset + SEARCH_PAGE_TOOLS)) {
    const definition = mcpToolDefs([tool])[0]!;
    const size = Buffer.byteLength(JSON.stringify(definition), "utf8");
    // Selection caps each schema at 56 KiB and description at 1024 characters;
    // one complete definition always fits within the 63 KiB page cap under
    // the 64 KiB tool-result budget. Never truncate a JSON schema.
    if (bytes + size > SEARCH_PAGE_BYTES) break;
    definitions.push(definition);
    bytes += size;
  }
  const next = offset + definitions.length;
  const payload: Record<string, unknown> = {
    tools: definitions,
    total: matches.length,
    next_offset: next < matches.length ? next : null,
  };
  if (status) {
    const connected = new Set(status.connected);
    const failed = status.failed ? [...status.failed] : [];
    const failedNames = new Set(failed.map((row) => row.name));
    const unconnected = status.configured.filter((name) => !connected.has(name) && !failedNames.has(name));
    payload.configured_servers = [...status.configured];
    payload.connected_servers = [...status.connected];
    payload.unconnected_servers = unconnected;
    if (failed.length > 0) payload.failed_servers = failed;
    if (definitions.length === 0 && unconnected.length > 0) {
      payload.hint = `Pass server with one of [${unconnected.join(", ")}] to connect and search its tools.`;
    }
  }
  return JSON.stringify(payload);
}

/** Preserve the existing session's routing, result budgets and cancellation. */
export async function callDiscoveredMcpTool(
  session: McpSession,
  input: unknown,
  options?: Parameters<McpSession["call"]>[2],
): ReturnType<McpSession["call"]> {
  if (!isRecord(input) || typeof input.name !== "string" || !isRecord(input.arguments)) {
    throw new Error("call_mcp_tool requires a name and an arguments object");
  }
  return session.call(input.name, input.arguments, options);
}
