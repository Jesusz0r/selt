/**
 * Curated catalog of common hosted developer MCP servers.
 *
 * Single canonical source shared by `/mcp` TUI commands and the Settings MCP tab.
 */

export type McpPresetAuth = "oauth" | "oauth-or-bearer" | "bearer" | "none";

export type McpPreset = {
  id: string;
  label: string;
  description: string;
  url: string;
  auth: McpPresetAuth;
  tokenLabel?: string;
};

export const MCP_CATALOG: readonly McpPreset[] = [
  {
    id: "railway",
    label: "Railway",
    description: "Deployments, services, variables, and logs on Railway",
    url: "https://mcp.railway.com",
    auth: "oauth-or-bearer",
    tokenLabel: "API Token",
  },
  {
    id: "vercel",
    label: "Vercel",
    description: "Projects, deployments, domains, and logs on Vercel",
    url: "https://mcp.vercel.com",
    auth: "oauth",
  },
  {
    id: "cloudflare",
    label: "Cloudflare",
    description: "Workers, R2, D1, KV, DNS, and Cloudflare APIs",
    url: "https://mcp.cloudflare.com/mcp",
    auth: "oauth-or-bearer",
    tokenLabel: "API Token",
  },
  {
    id: "stripe",
    label: "Stripe",
    description: "Payments, customers, subscriptions, and Stripe docs",
    url: "https://mcp.stripe.com",
    auth: "oauth-or-bearer",
    tokenLabel: "Restricted / Agent API Key",
  },
  {
    id: "github",
    label: "GitHub",
    description: "Repositories, issues, pull requests, and actions on GitHub",
    url: "https://api.githubcopilot.com/mcp/",
    auth: "oauth-or-bearer",
    tokenLabel: "Personal Access Token",
  },
  {
    id: "supabase",
    label: "Supabase",
    description: "Database, auth, migrations, and projects on Supabase",
    url: "https://mcp.supabase.com/mcp",
    auth: "oauth-or-bearer",
    tokenLabel: "Personal Access Token",
  },
];

export function findMcpPreset(id: string): McpPreset | null {
  const normalized = id.trim().toLowerCase();
  if (!normalized) return null;
  return MCP_CATALOG.find((preset) => preset.id === normalized) ?? null;
}
