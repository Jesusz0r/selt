/**
 * Kernel-sized MCP client (stdio or HTTP).
 *
 * The user config lists servers. This module connects, lists tools once,
 * and calls them. It is not a plugin loader. Tool schemas freeze at
 * connect; a new session reconnects.
 */

// Split into ./mcp/ modules (issue #38). This entry re-exports the public surface.
export { MAX_MCP_JSON_BYTES, MAX_MCP_SERVERS, MAX_MCP_TOOLS, MAX_MCP_TOOL_BYTES, MCP_PROTOCOL, MCP_RESULT_BYTES, canonicalMcpResourceUrl, editMcpConfig, inspectMcpConfig, jailMcpCwd, loadMcpConfigs, mcpHttpUrlError, parseMcpConfig, readMcpConfigFile, userMcpAuthPath, userMcpPath, writeMcpConfigFile } from "./mcp/config.ts";
export type { McpConfigEdit, McpInventoryEntry } from "./mcp/config.ts";
export { MCP_CATALOG, findMcpPreset } from "./mcp/catalog.ts";
export type { McpPreset, McpPresetAuth } from "./mcp/catalog.ts";
export { MCP_SLASH_USAGE, formatMcpPresets, formatMcpStatus, mcpServersNamedIn, parseMcpSlash } from "./mcp/command.ts";
export type { McpSlash } from "./mcp/command.ts";
export { authenticateMcpServer, mcpOAuthResourceUrls, mcpOAuthTokenForRequest, parseWwwAuthenticate, readMcpAuthStore, removeMcpOAuthToken, writeMcpAuthStore } from "./mcp/oauth.ts";
export type { McpOAuthTokenRecord } from "./mcp/oauth.ts";
export { KERNEL_TOOL_NAMES, mcpToolDefs, mcpToolName, normalizeInputSchema, normalizeMcpDiscovery, selectMcpTools } from "./mcp/tools.ts";
export type { McpClientTool, McpToolAnnotations } from "./mcp/tools.ts";
export { callDiscoveredMcpTool, mcpClientTools, searchMcpTools } from "./mcp/discovery.ts";
export type { McpDiscoveryStatus } from "./mcp/discovery.ts";
export { createMcpContinuation, normalizeMcpCallResult } from "./mcp/results.ts";
export type { McpCancellationScope, McpContinuation } from "./mcp/results.ts";
export { McpHttpStatusError, McpTransportError, mcpEnv, startMcp } from "./mcp/client.ts";
export type { McpServerReport, McpSession } from "./mcp/client.ts";
