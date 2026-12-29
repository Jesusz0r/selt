//! Canonical manifest of Selt capabilities exposed to external CLIs
//! (Claude Code, Codex, Muse Code, Grok, Gemini/`agy`) via the stdio MCP bridge,
//! `SessionStart` hook context, and `selt tools [--json]` CLI discovery.
//!
//! Single source of truth: `selt-agent`'s MCP bridge, `selt-runtime`'s external
//! CLI hook script, and `selt tools` all derive from this module so instructions
//! and advertised tools never drift apart.

use std::fmt::Write as _;

use serde_json::{Value, json};

/// Directory name under `~/.agents/skills/` and `~/.claude/skills/` for Selt's managed skill.
pub const MANAGED_SKILL_NAME: &str = "selt-tools";

/// Sentinel HTML comment proving a `SKILL.md` file is managed by Selt and safe to auto-refresh.
pub const MANAGED_SKILL_MARKER: &str = "<!-- selt-managed: selt-tools-skill -->";

/// Specification for one Selt tool exposed to external CLIs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExternalToolSpec {
    /// Exact tool name exposed by Selt's stdio MCP bridge (`tools/list`).
    pub mcp_tool: &'static str,
    /// Human-readable capability group for discovery output.
    pub category: &'static str,
    /// Equivalent `selt` CLI command on PATH, if one exists.
    pub cli_command: Option<&'static str>,
    /// Concise one-line description of what the tool does.
    pub summary: &'static str,
    /// Whether the tool mutates workspace/host state (blocked in Worldline candidates).
    pub mutating: bool,
}

/// Complete ordered catalog of Selt tools exposed over the external MCP bridge.
pub const EXTERNAL_TOOL_SPECS: &[ExternalToolSpec] = &[
    // Plan Board
    ExternalToolSpec {
        mcp_tool: "board_read",
        category: "Plan Board",
        cli_command: Some("selt board read [--topic <t>] [--kind <k>] [--json]"),
        summary: "Read active peer sessions, DAG tasks, and shared notes on the Plan Board.",
        mutating: false,
    },
    ExternalToolSpec {
        mcp_tool: "board_post",
        category: "Plan Board",
        cli_command: Some("selt board post [--topic <t>] [--kind <k>] [--no-broadcast] <message>"),
        summary: "Post or upsert a shared contract, decision, status, or blocker note.",
        mutating: true,
    },
    ExternalToolSpec {
        mcp_tool: "board_delete",
        category: "Plan Board",
        cli_command: Some("selt board delete (--id <note-id> | --topic <t>)"),
        summary: "Delete a shared Plan Board note by note ID or topic.",
        mutating: true,
    },
    ExternalToolSpec {
        mcp_tool: "plan_add",
        category: "Plan Board",
        cli_command: Some(
            "selt board task add [--id <id>] [--path <p>]... [--depends-on <id>]... <text>",
        ),
        summary: "Add or replace structured DAG tasks with file ownership and dependencies.",
        mutating: true,
    },
    ExternalToolSpec {
        mcp_tool: "plan_claim",
        category: "Plan Board",
        cli_command: Some("selt board task claim (--id <id> | --index <n> | --text <t>)"),
        summary: "Claim a specific pending task, acquire its file claims, and read contracts.",
        mutating: true,
    },
    ExternalToolSpec {
        mcp_tool: "plan_claim_next",
        category: "Plan Board",
        cli_command: Some("selt board task claim-next"),
        summary: "Claim the next ready, unclaimed Plan Board DAG task.",
        mutating: true,
    },
    ExternalToolSpec {
        mcp_tool: "plan_wait",
        category: "Plan Board",
        cli_command: Some("selt board task wait --task-id <id>... [--reason <r>]"),
        summary: "Enter StandBy waiting on prerequisite task IDs until they complete.",
        mutating: true,
    },
    ExternalToolSpec {
        mcp_tool: "plan_submit_review",
        category: "Plan Board",
        cli_command: Some(
            "selt board task review (--id <id> | --index <n>) [--reviewer <tid>] <summary>",
        ),
        summary: "Submit a claimed task for review and release its file claims.",
        mutating: true,
    },
    ExternalToolSpec {
        mcp_tool: "plan_complete",
        category: "Plan Board",
        cli_command: Some(
            "selt board task complete (--id <id> | --index <n>) [--outcome done|reopen|blocked]",
        ),
        summary: "Mark a task done, reopen it with feedback, or mark it blocked.",
        mutating: true,
    },
    ExternalToolSpec {
        mcp_tool: "plan_dispatch",
        category: "Plan Board",
        cli_command: Some(
            "selt board dispatch [--target <agent|claude|codex|grok|gemini|agy|muse>] [--id <id>]",
        ),
        summary: "Dispatch one task or a non-overlapping ready batch as live worker tabs.",
        mutating: true,
    },
    // File Claims
    ExternalToolSpec {
        mcp_tool: "claims_list",
        category: "File Claims",
        cli_command: Some("selt claims list [--json]"),
        summary: "List active file and directory ownership claims held by live sessions.",
        mutating: false,
    },
    ExternalToolSpec {
        mcp_tool: "claims_acquire",
        category: "File Claims",
        cli_command: Some("selt claims acquire [--reason <r>] <path>..."),
        summary: "Acquire exclusive file/directory ownership claims before editing.",
        mutating: true,
    },
    ExternalToolSpec {
        mcp_tool: "claims_release",
        category: "File Claims",
        cli_command: Some("selt claims release [path...]"),
        summary: "Release file/directory ownership claims held by this session.",
        mutating: true,
    },
    // Sessions & Messaging
    ExternalToolSpec {
        mcp_tool: "sessions_list",
        category: "Sessions & Messaging",
        cli_command: Some("selt sessions list [--json]"),
        summary: "List live Selt agent, external CLI, and shell tabs in this project.",
        mutating: false,
    },
    ExternalToolSpec {
        mcp_tool: "sessions_read",
        category: "Sessions & Messaging",
        cli_command: Some("selt sessions read (--terminal <id> | --session <id>) [--limit <n>]"),
        summary: "Read a live or saved session transcript in this project.",
        mutating: false,
    },
    ExternalToolSpec {
        mcp_tool: "sessions_search",
        category: "Sessions & Messaging",
        cli_command: Some("selt sessions search <query...> [--limit <n>]"),
        summary: "Search saved Selt agent transcripts in this project.",
        mutating: false,
    },
    ExternalToolSpec {
        mcp_tool: "sessions_send",
        category: "Sessions & Messaging",
        cli_command: Some(
            "selt sessions send (--terminal <id> | --session <id>) [--notify-on-done] <message>",
        ),
        summary: "Send a direct peer message to another live agent or external CLI session.",
        mutating: true,
    },
    ExternalToolSpec {
        mcp_tool: "sessions_close",
        category: "Sessions & Messaging",
        cli_command: Some("selt sessions close (--terminal <id> | --session <id>) [--force]"),
        summary: "Close a finished descendant or orphaned session tab.",
        mutating: true,
    },
    ExternalToolSpec {
        mcp_tool: "inbox_read",
        category: "Sessions & Messaging",
        cli_command: Some("selt inbox [--peek] [--json]"),
        summary: "Read (and drain unless peek/drain=false) peer mail, broadcasts, and wakes.",
        mutating: true,
    },
    // Delegation
    ExternalToolSpec {
        mcp_tool: "handoff",
        category: "Delegation",
        cli_command: Some(
            "selt handoff [--target <agent|claude|codex|grok|gemini|agy|muse>] [--path <p>]... <prompt>",
        ),
        summary: "Open a visible interactive worker tab (Selt agent or external CLI).",
        mutating: true,
    },
    // Web Preview
    ExternalToolSpec {
        mcp_tool: "preview",
        category: "Web Preview",
        cli_command: Some(
            "selt preview <url|open|status|screenshot|snapshot|click|fill|type|press|batch|wait|scroll|viewport|logs|handoff|close>",
        ),
        summary: "Control Selt's isolated Web Preview browser pane (prefer action='batch' for multi-step flows).",
        mutating: true,
    },
    // Workspace & Verify
    ExternalToolSpec {
        mcp_tool: "open",
        category: "Workspace & Verify",
        cli_command: Some("selt open <path[:line[:col]]> [--no-focus]"),
        summary: "Open a file (optionally at line:col) or project directory in Selt desktop.",
        mutating: true,
    },
    ExternalToolSpec {
        mcp_tool: "verify",
        category: "Workspace & Verify",
        cli_command: Some("selt verify [--wait] [--json]"),
        summary: "Run Selt's configured Verify checks for the active terminal.",
        mutating: true,
    },
    ExternalToolSpec {
        mcp_tool: "attention",
        category: "Workspace & Verify",
        cli_command: Some("selt attention"),
        summary: "List active attention items (blocked runs, failed checks, missed schedules).",
        mutating: false,
    },
    // Schedules
    ExternalToolSpec {
        mcp_tool: "schedule",
        category: "Schedules",
        cli_command: None,
        summary: "List, create, pause, resume, run, or delete persistent scheduled agent tasks.",
        mutating: true,
    },
];

/// High-level workflow guidance returned in the MCP `initialize` response (`result.instructions`).
///
/// Kept concise so every MCP-capable CLI (Claude Code, Codex, Muse Code) learns how
/// Selt's tools fit together without bloating system prompts or writing to disk.
pub fn mcp_bridge_instructions() -> String {
    [
        "You are connected to Selt desktop for this project via the `selt` MCP server.",
        "- Multi-agent coordination: read `board_read`, define DAG work with `plan_add`, publish shared interfaces via `board_post` (`kind=\"contract\"`), and claim or dispatch work with `plan_claim_next`, `plan_dispatch`, or `handoff`.",
        "- Safe parallel edits & peer messaging: acquire file ownership (`claims_acquire`) before editing shared files, submit or finish tasks (`plan_submit_review`, `plan_complete`), read peer mail (`inbox_read`), inspect or message peers (`sessions_list`, `sessions_read`, `sessions_send`), and close finished worker tabs (`sessions_close`).",
        "- Web Preview & workspace checks: inspect or automate web UIs with `preview` (prefer `action=\"batch\"` for multi-step flows), run project verification via `verify`, open files in the editor via `open`, inspect alerts via `attention`, or manage recurring tasks via `schedule`.",
        "- Full CLI parity: run `selt tools` (or `selt tools --json`) in a shell for all tools and `selt` CLI commands.",
    ]
    .join("\n")
}

/// Compact context injected on `SessionStart` by Selt's external CLI hook script.
///
/// Reaches both MCP-attached CLIs (Claude, Codex, Muse) and CLI-only CLIs (Grok, Gemini/`agy`).
pub fn hook_session_context() -> String {
    [
        "You are running inside Selt desktop. Use the `selt` MCP tools (if attached) or the `selt` CLI on PATH for this workspace (run `selt tools` or `selt tools --json` for the complete list):",
        "- Plan Board, claims & delegation: `board_read`/`board_post`/`board_delete`, `plan_add`/`plan_claim`/`plan_claim_next`/`plan_wait`/`plan_submit_review`/`plan_complete`/`plan_dispatch`, `claims_list`/`claims_acquire`/`claims_release`, `handoff` (CLI: `selt board ...`, `selt claims ...`, `selt handoff ...`).",
        "- Sessions & inbox: `sessions_list`/`sessions_read`/`sessions_search`/`sessions_send`/`sessions_close`, `inbox_read` (CLI: `selt sessions ...`, `selt inbox [--peek]`).",
        "- Web Preview, workspace & schedules: `preview` (CLI: `selt preview --help`), `open` (`selt open <path[:line]>`), `verify` (`selt verify [--wait]`), `attention` (`selt attention`), `schedule` (MCP).",
    ]
    .join("\n")
}

/// Human-readable catalog printed by `selt tools`.
pub fn format_cli_tools_text() -> String {
    let mut out = String::new();
    let _ = writeln!(
        out,
        "Selt tools for external CLIs (v{} — {} tools)\n",
        env!("CARGO_PKG_VERSION"),
        EXTERNAL_TOOL_SPECS.len()
    );
    let mut current_category = "";
    for spec in EXTERNAL_TOOL_SPECS {
        if spec.category != current_category {
            if !current_category.is_empty() {
                out.push('\n');
            }
            current_category = spec.category;
            let _ = writeln!(out, "{current_category}:");
        }
        let access = if spec.mutating {
            "mutating"
        } else {
            "read-only"
        };
        let _ = writeln!(out, "  {} ({access}) — {}", spec.mcp_tool, spec.summary);
        match spec.cli_command {
            Some(cli) => {
                let _ = writeln!(out, "    CLI: {cli}");
            }
            None => {
                let _ = writeln!(out, "    CLI: (MCP only)");
            }
        }
    }
    out.push_str(
        "\nRun `selt tools --json` for machine-readable output, or `selt <command> --help` for detailed flags.",
    );
    out
}

/// Machine-readable catalog printed by `selt tools --json`.
pub fn cli_tools_json() -> Value {
    let tools: Vec<Value> = EXTERNAL_TOOL_SPECS
        .iter()
        .map(|spec| {
            json!({
                "mcp_tool": spec.mcp_tool,
                "category": spec.category,
                "cli_command": spec.cli_command,
                "summary": spec.summary,
                "mutating": spec.mutating,
            })
        })
        .collect();
    json!({
        "version": env!("CARGO_PKG_VERSION"),
        "instructions": mcp_bridge_instructions(),
        "tools": tools,
    })
}

/// Canonical `SKILL.md` content for the managed `selt-tools` skill installed for external CLIs.
///
/// Generated directly from `EXTERNAL_TOOL_SPECS` so the skill stays synchronized with Selt's
/// MCP bridge and `selt` CLI across upgrades. Users who remove `MANAGED_SKILL_MARKER` keep
/// full ownership of their customized file.
pub fn render_external_tools_skill_md() -> String {
    let mut out = String::new();
    let _ = writeln!(out, "---");
    let _ = writeln!(out, "name: {MANAGED_SKILL_NAME}");
    let _ = writeln!(
        out,
        "description: Selt desktop tools for external CLIs — Plan Board, claims, sessions, handoff, Web Preview, verify, and schedules."
    );
    let _ = writeln!(out, "---");
    out.push('\n');
    let _ = writeln!(out, "{MANAGED_SKILL_MARKER}");
    let _ = writeln!(
        out,
        "<!-- Auto-maintained by Selt v{}. Remove the marker above to customize without overwrite. -->",
        env!("CARGO_PKG_VERSION")
    );
    out.push('\n');
    out.push_str("# Selt Desktop Tools\n\n");
    out.push_str(
        "Use this guide when running an external coding CLI (Claude Code, Codex, Muse Code, Grok, Gemini/`agy`) inside Selt desktop. Prefer the attached `selt` MCP tools when available; otherwise call the equivalent `selt` CLI command on `PATH`.\n\n",
    );
    out.push_str("## Core Workflows\n\n");
    out.push_str(
        "1. **Multi-agent Plan Board & contracts:** Read the board (`board_read`), publish shared interfaces before parallel edits (`board_post` with `kind=\"contract\"`, `topic=\"contract:<area>\"`), create structured DAG tasks (`plan_add`), and claim or dispatch work (`plan_claim_next`, `plan_dispatch`, or `handoff`).\n",
    );
    out.push_str(
        "2. **Safe parallel edits, review loop & peer messaging:** Acquire exclusive file ownership (`claims_acquire`) before modifying shared files, submit work (`plan_submit_review`), and check peer mail (`inbox_read`). When coordinating workers, keep worker tabs open, audit the actual code and tests on disk, and send concrete `file:line` fixes back to the owning worker tab (`sessions_send` with `notify_on_done=true` + `plan_complete` with `outcome=\"reopen\"`) instead of patching delegated modules directly. Mark tasks `done` and close worker tabs (`sessions_close`) only after full verification passes.\n",
    );
    out.push_str(
        "3. **Web Preview, verification & schedules:** Automate or inspect web apps in Selt's isolated browser via `preview` (prefer `action=\"batch\"` for multi-step flows), run configured checks with `verify` (`wait=true` waits up to 5 minutes), jump the user to code via `open`, check alerts via `attention`, or manage recurring tasks via `schedule`.\n",
    );
    out.push_str(
        "4. **Worldline isolation:** Inside an isolated Worldline candidate (`SELT_WORLDLINE_CANDIDATE=1`), read-only tools (`board_read`, `claims_list`, `sessions_list`, `sessions_read`, `sessions_search`, `attention`, `schedule(action=\"list\")`) work while mutating host calls are blocked.\n\n",
    );
    out.push_str("## Tool Reference\n\n");
    out.push_str("| Category | MCP tool | `selt` CLI | Access | Purpose |\n");
    out.push_str("| --- | --- | --- | --- | --- |\n");
    for spec in EXTERNAL_TOOL_SPECS {
        let access = if spec.mutating {
            "mutating"
        } else {
            "read-only"
        };
        let cli_cell = match spec.cli_command {
            Some(cmd) => format!("`{}`", cmd.replace('|', "\\|")),
            None => "*(MCP only)*".to_string(),
        };
        let summary = spec.summary.replace('|', "\\|");
        let _ = writeln!(
            out,
            "| {} | `{}` | {} | {} | {} |",
            spec.category, spec.mcp_tool, cli_cell, access, summary
        );
    }
    out.push_str("\n## Live Discovery\n\n");
    out.push_str("- Full text catalog: `selt tools`\n");
    out.push_str("- Machine-readable JSON: `selt tools --json`\n");
    out.push_str("- Per-command flags: `selt <command> --help` (e.g. `selt preview --help`, `selt board --help`)\n");
    out
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use super::*;

    #[test]
    fn specs_have_unique_non_empty_names_and_valid_fields() {
        let mut seen = HashSet::new();
        for spec in EXTERNAL_TOOL_SPECS {
            assert!(!spec.mcp_tool.is_empty());
            assert!(!spec.category.is_empty());
            assert!(!spec.summary.is_empty());
            assert!(
                seen.insert(spec.mcp_tool),
                "duplicate external tool spec: {}",
                spec.mcp_tool
            );
            if let Some(cli) = spec.cli_command {
                assert!(
                    cli.starts_with("selt "),
                    "cli_command for {} must start with `selt `: {cli}",
                    spec.mcp_tool
                );
            }
        }
    }

    #[test]
    fn instructions_and_hook_context_stay_compact_and_mention_discovery() {
        let mcp = mcp_bridge_instructions();
        assert!(!mcp.is_empty());
        assert!(mcp.len() < 1500, "mcp instructions too long: {}", mcp.len());
        assert!(mcp.contains("board_read"));
        assert!(mcp.contains("selt tools"));
        assert!(mcp.contains("schedule"));
        assert!(mcp.contains("verify"));

        let hook = hook_session_context();
        assert!(!hook.is_empty());
        assert!(hook.len() < 1500, "hook context too long: {}", hook.len());
        assert!(hook.contains("selt tools"));
        assert!(hook.contains("selt board"));
        assert!(hook.contains("selt preview"));
    }

    #[test]
    fn format_text_and_json_cover_every_spec() {
        let text = format_cli_tools_text();
        for spec in EXTERNAL_TOOL_SPECS {
            assert!(
                text.contains(spec.mcp_tool),
                "text missing {}",
                spec.mcp_tool
            );
        }

        let payload = cli_tools_json();
        let arr = payload["tools"].as_array().unwrap();
        assert_eq!(arr.len(), EXTERNAL_TOOL_SPECS.len());
        assert!(
            payload["instructions"]
                .as_str()
                .is_some_and(|s| !s.is_empty())
        );
    }

    #[test]
    fn managed_skill_markdown_has_frontmatter_marker_and_all_tools() {
        let md = render_external_tools_skill_md();
        assert!(md.starts_with("---\nname: selt-tools\n"));
        assert!(md.contains(MANAGED_SKILL_MARKER));
        assert!(
            md.len() < 8_192,
            "skill markdown unexpectedly large: {}",
            md.len()
        );
        for spec in EXTERNAL_TOOL_SPECS {
            assert!(
                md.contains(&format!("`{}`", spec.mcp_tool)),
                "skill markdown missing MCP tool {}",
                spec.mcp_tool
            );
        }
        assert!(md.contains("selt tools --json"));
    }
}
