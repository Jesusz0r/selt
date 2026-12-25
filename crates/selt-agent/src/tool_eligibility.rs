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
            "spawn_subagent" | "message_subagent" | "handoff" | "schedule" | "secret" | "desktop"
        )
    {
        return true;
    }
    scope.worldline_candidate
        && matches!(
            name,
            "spawn_subagent" | "handoff" | "schedule" | "secret" | "desktop"
        )
}

/// Pure helper evaluating host tool visibility without reading process environment.
pub fn is_host_tool_available_with(
    name: &str,
    preview_available: bool,
    browser_available: bool,
    desktop_available: bool,
) -> bool {
    match name {
        "preview" | "handoff" | "schedule" | "secret" => preview_available,
        "browser" => !preview_available && browser_available,
        "desktop" => desktop_available,
        _ => true,
    }
}

/// True when the host environment exposes the backing runtime/binary for `name`.
pub fn is_host_tool_available(name: &str) -> bool {
    is_host_tool_available_with(
        name,
        crate::tools::preview::is_preview_available(),
        crate::tools::browser::is_browser_available(),
        crate::tools::desktop::is_desktop_available(),
    )
}

/// Omit `sessions` in depth >= 1 background subagents when desktop IPC is unavailable
/// so child runs do not waste schema tokens on actions that fail with SELT_CLI_SOCK missing.
pub fn subagent_omits_tool(name: &str, depth: u32, ipc_available: bool) -> bool {
    depth >= crate::subagents::MAX_SUBAGENT_DEPTH && !ipc_available && name == "sessions"
}

/// Process-stable omissions including `read_only` subagent schema filtering (omits refused
/// write/shell/UI/network tools from declared schemas so read-only runs save schema tokens).
pub fn session_omits_tool_for_mode(name: &str, scope: SessionToolScope, read_only: bool) -> bool {
    session_omits_tool(name, scope)
        || (read_only && read_only_rejects_tool(name))
        || !is_host_tool_available(name)
}

/// True when a `/plan` turn must refuse executing `name` without changing declared schemas.
/// `spawn_subagent` and `message_subagent` are gated per-call in `engine_subagents` to permit
/// `read_only=true` research subagents while refusing writable subagents and write claims.
pub fn plan_turn_rejects_tool(name: &str) -> bool {
    !READ_TOOLS.contains(&name)
        && !matches!(
            name,
            "search_mcp_tools" | "spawn_subagent" | "message_subagent"
        )
}

/// True when a `read_only` research subagent must refuse executing `name`.
pub fn read_only_rejects_tool(name: &str) -> bool {
    !READ_TOOLS.contains(&name) || name == "fetch"
}

/// Discovery tools stay declared when at least one configured or connected MCP server exists.
pub fn mcp_discovery_declared(catalog_size: usize, configured_servers: usize) -> bool {
    catalog_size > 0 || configured_servers > 0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn browser_is_hidden_when_preview_is_available() {
        assert!(is_host_tool_available_with("preview", true, true, false));
        assert!(!is_host_tool_available_with("browser", true, true, false));

        assert!(!is_host_tool_available_with("preview", false, true, false));
        assert!(is_host_tool_available_with("browser", false, true, false));

        assert!(!is_host_tool_available_with("preview", false, false, false));
        assert!(!is_host_tool_available_with("browser", false, false, false));

        assert!(is_host_tool_available_with("desktop", true, true, true));
        assert!(!is_host_tool_available_with("desktop", false, true, false));
        assert!(is_host_tool_available_with(
            "read_file",
            false,
            false,
            false
        ));
        assert!(is_host_tool_available_with("bash", true, true, true));
    }

    #[test]
    fn desktop_is_omitted_in_worldlines_and_restricted_subagents() {
        let normal = SessionToolScope {
            worldline_candidate: false,
            subagent_tools_visible: true,
        };
        let worldline = SessionToolScope {
            worldline_candidate: true,
            subagent_tools_visible: true,
        };
        let deep_subagent = SessionToolScope {
            worldline_candidate: false,
            subagent_tools_visible: false,
        };
        assert!(!session_omits_tool("desktop", normal));
        assert!(session_omits_tool("desktop", worldline));
        assert!(session_omits_tool("desktop", deep_subagent));
    }

    #[test]
    fn subagent_omits_sessions_without_ipc_at_max_depth() {
        assert!(subagent_omits_tool("sessions", 1, false));
        assert!(subagent_omits_tool("sessions", 2, false));
        assert!(!subagent_omits_tool("sessions", 1, true));
        assert!(!subagent_omits_tool("sessions", 0, false));
        assert!(!subagent_omits_tool("read_file", 1, false));
        assert!(!plan_turn_rejects_tool("spawn_subagent"));
        assert!(!plan_turn_rejects_tool("message_subagent"));
        assert!(!plan_turn_rejects_tool("symbols"));
        assert!(!read_only_rejects_tool("symbols"));
        assert!(plan_turn_rejects_tool("patch"));
        assert!(read_only_rejects_tool("patch"));
        assert!(read_only_rejects_tool("spawn_subagent"));
        assert!(read_only_rejects_tool("message_subagent"));
    }
}
