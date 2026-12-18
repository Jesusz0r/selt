//! Process-stable tool declaration visibility vs turn-scoped admission gates.
//!
//! `/plan` never removes schemas from Zone 1-2 (P1); instead, admission refuses
//! mutating/shell/MCP calls while keeping only read tools and `search_mcp_tools`.

use crate::tool_dispatch::READ_TOOLS;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SessionToolScope {
    pub worldline_candidate: bool,
    pub subagent_tools_visible: bool,
}

/// Process-stable omissions from session tool declarations (not turn-scoped).
pub fn session_omits_tool(name: &str, scope: SessionToolScope) -> bool {
    if !scope.subagent_tools_visible
        && matches!(
            name,
            "spawn_subagent" | "message_subagent" | "handoff" | "schedule" | "secret"
        )
    {
        return true;
    }
    scope.worldline_candidate
        && matches!(name, "spawn_subagent" | "handoff" | "schedule" | "secret")
}

/// True when the host environment exposes the backing runtime/binary for `name`.
pub fn is_host_tool_available(name: &str) -> bool {
    match name {
        "preview" | "handoff" | "schedule" | "secret" => {
            crate::tools::preview::is_preview_available()
        }
        "browser" => crate::tools::browser::is_browser_available(),
        "desktop" => crate::tools::desktop::is_desktop_available(),
        _ => true,
    }
}

/// Process-stable omissions including `read_only` subagent schema filtering (omits refused
/// write/shell/UI/network tools from declared schemas so read-only runs save schema tokens).
pub fn session_omits_tool_for_mode(name: &str, scope: SessionToolScope, read_only: bool) -> bool {
    session_omits_tool(name, scope)
        || (read_only && read_only_rejects_tool(name))
        || !is_host_tool_available(name)
}

/// True when a `/plan` turn must refuse executing `name` without changing declared schemas.
pub fn plan_turn_rejects_tool(name: &str) -> bool {
    !READ_TOOLS.contains(&name) && name != "search_mcp_tools"
}

/// True when a `read_only` research subagent must refuse executing `name`.
pub fn read_only_rejects_tool(name: &str) -> bool {
    !READ_TOOLS.contains(&name) || name == "fetch"
}

/// Discovery tools stay declared when at least one configured or connected MCP server exists.
pub fn mcp_discovery_declared(catalog_size: usize, configured_servers: usize) -> bool {
    catalog_size > 0 || configured_servers > 0
}
