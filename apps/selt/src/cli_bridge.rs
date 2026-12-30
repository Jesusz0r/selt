//! Desktop CLI control server bridge (`v0.1.80:electron/cli-server.ts` + `cli-client.ts`).
//!
//! 1. Thin CLI subcommand client mode (`selt open|verify|preview|attention`) before GUI launch.
//! 2. Desktop `CliControlServer` lifecycle, `SELT_CLI_SOCK`/`SELT_CLI_TOKEN` env export,
//!    and live command dispatch (including blocking Web Preview `handoff`).

use std::path::PathBuf;
use std::time::Duration;

use selt_computer::{BATCH_CLI_SERVER_TIMEOUT_MS, ComputerObserveMode};
use selt_runtime::cli_server::{
    CLI_USAGE, CliControlResponse, CliControlServer, PendingCliCommand, discover_cli_control,
    parse_cli_subcommand, send_cli_command,
};
use selt_shared::project_keys::canonicalize_project_key;
use selt_shared::web_preview::{
    HandoffDecision, PreviewAgentRequest, PreviewBatchStep, PreviewGetProperty, PreviewLogKind,
    PreviewMouseButton, PreviewScrollDirection, ScreenshotFormat, WebPreviewRect,
    WebPreviewViewport, validate_preview_batch_steps,
};
use selt_shared::{print_stdout_safe, println_stderr_safe, println_stdout_safe};
use serde_json::{Value, json};

use crate::app::AppState;
use crate::bg_ops::PendingPreviewRpc;
use crate::notifications::collect_attention_entries;

fn prepare_cli_command_with_env(
    mut command: Value,
    lookup: impl Fn(&str) -> Option<String>,
) -> Result<(Value, bool), String> {
    let cmd_type = command
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let get_non_empty = |key: &str| {
        lookup(key)
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty())
    };
    let mut want_json = false;
    match cmd_type.as_str() {
        "plan_board_read"
        | "plan_board_post"
        | "plan_board_delete"
        | "plan_task_add"
        | "plan_task_claim"
        | "plan_task_claim_next"
        | "plan_task_wait"
        | "plan_task_submit_review"
        | "plan_task_complete"
        | "plan_task_dispatch"
        | "claims_list"
        | "claims_acquire"
        | "claims_release"
        | "inbox_read"
        | "session_list_live"
        | "session_read"
        | "session_search"
        | "session_send"
        | "session_close" => {
            let is_mutating = matches!(
                cmd_type.as_str(),
                "plan_board_post"
                    | "plan_board_delete"
                    | "plan_task_add"
                    | "plan_task_claim"
                    | "plan_task_claim_next"
                    | "plan_task_wait"
                    | "plan_task_submit_review"
                    | "plan_task_complete"
                    | "plan_task_dispatch"
                    | "claims_acquire"
                    | "claims_release"
                    | "inbox_read"
                    | "session_send"
                    | "session_close"
            );
            let project_key = get_non_empty("SELT_PROJECT_KEY");
            let terminal_id = get_non_empty("SELT_TERMINAL_ID");
            let worldline_candidate = get_non_empty("SELT_WORLDLINE_CANDIDATE");
            if is_mutating {
                if worldline_candidate.as_deref() == Some("1") {
                    return Err(
                        "Cannot mutate the Plan Board or sibling sessions from an isolated Worldline candidate terminal."
                            .to_string(),
                    );
                }
                if project_key.is_none() && terminal_id.is_none() {
                    return Err(
                        "Refusing unscoped mutating command: run from inside a Selt terminal (missing SELT_PROJECT_KEY and SELT_TERMINAL_ID)."
                            .to_string(),
                    );
                }
            }
            if let Some(map) = command.as_object_mut() {
                want_json = map
                    .remove("json")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                if let Some(pk) = project_key {
                    map.entry("projectKey".to_string())
                        .or_insert_with(|| Value::String(canonicalize_project_key(&pk)));
                }
                if let Some(tid) = terminal_id {
                    map.entry("terminalId".to_string())
                        .or_insert_with(|| Value::String(tid.clone()));
                    map.entry("sourceTerminalId".to_string())
                        .or_insert_with(|| Value::String(tid));
                }
                if worldline_candidate.as_deref() == Some("1") {
                    map.insert("worldlineCandidate".to_string(), Value::Bool(true));
                }
            }
        }
        "handoff" => {
            let worldline_candidate = get_non_empty("SELT_WORLDLINE_CANDIDATE");
            if worldline_candidate.as_deref() == Some("1") {
                return Err(
                    "Cannot dispatch handoff sessions from an isolated Worldline candidate terminal."
                        .to_string(),
                );
            }
            let project_key = get_non_empty("SELT_PROJECT_KEY");
            let terminal_id = get_non_empty("SELT_TERMINAL_ID");
            if let Some(map) = command.as_object_mut() {
                want_json = map
                    .remove("json")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                if let Some(pk) = project_key {
                    map.entry("projectKey".to_string())
                        .or_insert_with(|| Value::String(canonicalize_project_key(&pk)));
                }
                if let Some(tid) = terminal_id {
                    map.entry("terminalId".to_string())
                        .or_insert_with(|| Value::String(tid));
                }
            }
        }
        "preview" => {
            if let Some(map) = command.as_object_mut() {
                if let Some(project_key) = get_non_empty("SELT_PROJECT_KEY") {
                    map.entry("projectId".to_string())
                        .or_insert_with(|| Value::String(canonicalize_project_key(&project_key)));
                }
                if let Some(terminal_id) = get_non_empty("SELT_TERMINAL_ID") {
                    map.entry("terminalId".to_string())
                        .or_insert_with(|| Value::String(terminal_id));
                }
                if get_non_empty("SELT_EXTERNAL_CLI").is_some() {
                    map.insert("externalCli".to_string(), Value::Bool(true));
                }
            }
        }
        "verify" => {
            want_json = command
                .get("json")
                .and_then(Value::as_bool)
                .unwrap_or(false);
        }
        _ => {}
    }
    Ok((command, want_json))
}

fn format_plan_board_read_text(data: &Value) -> String {
    let mut lines = Vec::new();
    let project_key = data
        .get("projectKey")
        .and_then(Value::as_str)
        .unwrap_or("unknown");
    let paused = data.get("paused").and_then(Value::as_bool).unwrap_or(false);
    if paused {
        lines.push(format!("Plan Board ({project_key}) [PAUSED]"));
    } else {
        lines.push(format!("Plan Board ({project_key})"));
    }
    if let Some(err) = data
        .get("notesLoadError")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        lines.push(format!("WARNING: notes load error: {err}"));
    }
    if let Some(sessions) = data.get("sessions").and_then(Value::as_array)
        && !sessions.is_empty()
    {
        lines.push("Sessions:".to_string());
        for s in sessions {
            let tid = s.get("terminalId").and_then(Value::as_str).unwrap_or("?");
            let title = s.get("title").and_then(Value::as_str).unwrap_or("session");
            let status = s.get("status").and_then(Value::as_str).unwrap_or("unknown");
            let messageable = s
                .get("messageable")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let mut line = format!("- {tid} {title} [{status}]");
            if !messageable {
                line.push_str(" (board-only)");
            }
            if let Some(paths) = s.get("paths").and_then(Value::as_array)
                && !paths.is_empty()
            {
                let joined: Vec<&str> = paths.iter().filter_map(Value::as_str).collect();
                if !joined.is_empty() {
                    line.push_str(&format!(" paths=[{}]", joined.join(", ")));
                }
            }
            lines.push(line);
        }
    }
    if let Some(tasks) = data.get("tasks").and_then(Value::as_array) {
        let open: Vec<&Value> = tasks
            .iter()
            .filter(|t| t.get("state").and_then(Value::as_str) != Some("done"))
            .collect();
        if !open.is_empty() {
            lines.push("Open tasks:".to_string());
            for t in open {
                let state = t.get("state").and_then(Value::as_str).unwrap_or("pending");
                let text = t.get("text").and_then(Value::as_str).unwrap_or("");
                let mut line = format!("- [{state}] {text}");
                if let Some(id) = t
                    .get("id")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    line.push_str(&format!(" [id:{id}]"));
                }
                if let Some(rtid) = t
                    .get("reviewerTerminalId")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    line.push_str(&format!(" (reviewer: {rtid})"));
                } else if let Some(rtgt) = t
                    .get("reviewerTarget")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    if let Some(rmod) = t
                        .get("reviewerModel")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                    {
                        line.push_str(&format!(" (reviewer: {rtgt}/{rmod})"));
                    } else {
                        line.push_str(&format!(" (reviewer: {rtgt})"));
                    }
                }
                lines.push(line);
            }
        }
    }
    if let Some(notes) = data.get("notes").and_then(Value::as_array)
        && !notes.is_empty()
    {
        lines.push("Notes:".to_string());
        for n in notes {
            let topic = n.get("topic").and_then(Value::as_str).unwrap_or("general");
            let rev = n.get("revision").and_then(Value::as_u64).unwrap_or(1);
            let kind = n.get("kind").and_then(Value::as_str);
            let author = n
                .get("authorTitle")
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
                .or_else(|| n.get("authorTerminalId").and_then(Value::as_str))
                .unwrap_or("unknown");
            let body = n.get("body").and_then(Value::as_str).unwrap_or("");
            let meta = match kind {
                Some(k) => format!("{k} v{rev}, {author}"),
                None => format!("v{rev}, {author}"),
            };
            lines.push(format!("- [{topic}] ({meta}): {body}"));
        }
    }
    if lines.len() == 1 {
        lines.push("(no active sessions, open tasks, or shared notes)".to_string());
    }
    lines.join("\n")
}

fn format_session_list_text(data: &Value) -> String {
    let Some(sessions) = data.get("sessions").and_then(Value::as_array) else {
        return "No live sessions in this project.".to_string();
    };
    if sessions.is_empty() {
        return "No live sessions in this project.".to_string();
    }
    let mut lines = Vec::with_capacity(sessions.len());
    for s in sessions {
        let tid = s.get("terminalId").and_then(Value::as_str).unwrap_or("?");
        let title = s.get("title").and_then(Value::as_str).unwrap_or("session");
        let kind = s.get("kind").and_then(Value::as_str).unwrap_or("unknown");
        let cli = s.get("cli").and_then(Value::as_str);
        let busy = s.get("busy").and_then(Value::as_bool).unwrap_or(false);
        let exited = s.get("exited").and_then(Value::as_bool).unwrap_or(false);
        let messageable = s
            .get("messageable")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let is_self = s.get("isSelf").and_then(Value::as_bool).unwrap_or(false);
        let state = if exited {
            "exited"
        } else if busy {
            "busy"
        } else {
            "idle"
        };
        let kind_label = match cli {
            Some(c) => format!("{kind}:{c}"),
            None => kind.to_string(),
        };
        let mut line = format!("- {tid} {title} ({kind_label}) [{state}]");
        if is_self {
            line.push_str(" (self)");
        }
        if !messageable {
            line.push_str(" (board-only)");
        }
        if let Some(sid) = s
            .get("sessionId")
            .and_then(Value::as_str)
            .filter(|v| !v.is_empty())
        {
            line.push_str(&format!(" session={sid}"));
        }
        if let Some(ptid) = s
            .get("parentTerminalId")
            .and_then(Value::as_str)
            .filter(|v| !v.is_empty())
        {
            line.push_str(&format!(" parent={ptid}"));
        }
        lines.push(line);
    }
    lines.join("\n")
}

fn format_session_search_text(data: &Value) -> String {
    let query = data.get("query").and_then(Value::as_str).unwrap_or("");
    let Some(hits) = data.get("hits").and_then(Value::as_array) else {
        return format!("No session matches for '{query}'.");
    };
    if hits.is_empty() {
        return format!("No session matches for '{query}'.");
    }
    let mut lines = Vec::with_capacity(hits.len());
    for h in hits {
        let sid = h.get("session_id").and_then(Value::as_str).unwrap_or("?");
        let role = h.get("role").and_then(Value::as_str).unwrap_or("?");
        let seq = h.get("storage_seq").and_then(Value::as_u64).unwrap_or(0);
        let name = h
            .get("name")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty());
        let snippet = h.get("snippet").and_then(Value::as_str).unwrap_or("");
        if let Some(n) = name {
            lines.push(format!("- {sid} ({n}) [{role}#{seq}]: {snippet}"));
        } else {
            lines.push(format!("- {sid} [{role}#{seq}]: {snippet}"));
        }
    }
    lines.join("\n")
}

fn format_claims_list_text(data: &Value) -> String {
    let Some(claims) = data.get("claims").and_then(Value::as_array) else {
        return "No active file claims in this project.".to_string();
    };
    if claims.is_empty() {
        return "No active file claims in this project.".to_string();
    }
    let mut lines = Vec::with_capacity(claims.len());
    for c in claims {
        let tid = c
            .get("ownerTerminalId")
            .or_else(|| c.get("owner_terminal_id"))
            .and_then(Value::as_str)
            .unwrap_or("?");
        let title = c
            .get("ownerTitle")
            .or_else(|| c.get("owner_title"))
            .and_then(Value::as_str)
            .unwrap_or("session");
        let paths: Vec<&str> = c
            .get("paths")
            .and_then(Value::as_array)
            .map(|a| a.iter().filter_map(Value::as_str).collect())
            .unwrap_or_default();
        let reason = c
            .get("reason")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(|r| format!(" — {r}"))
            .unwrap_or_default();
        lines.push(format!("- {tid} ({title}): [{}]{reason}", paths.join(", ")));
    }
    lines.join("\n")
}

fn format_cli_response_output(
    cmd_type: &str,
    want_json: bool,
    resp: &CliControlResponse,
) -> Option<String> {
    if want_json {
        if let Some(data) = &resp.data {
            return Some(serde_json::to_string_pretty(data).unwrap_or_else(|_| data.to_string()));
        }
        return resp.message.clone();
    }
    match (cmd_type, resp.data.as_ref()) {
        ("plan_board_read", Some(data)) => Some(format_plan_board_read_text(data)),
        ("session_list_live", Some(data)) => Some(format_session_list_text(data)),
        ("session_read", Some(data)) => data
            .get("text")
            .and_then(Value::as_str)
            .map(ToString::to_string),
        ("session_search", Some(data)) => Some(format_session_search_text(data)),
        ("claims_list", Some(data)) => Some(format_claims_list_text(data)),
        ("inbox_read", Some(data)) => {
            let formatted = data
                .get("formatted")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty());
            match formatted {
                Some(text) => Some(text.to_string()),
                None => resp.message.clone(),
            }
        }
        _ => resp.message.clone().or_else(|| {
            resp.data
                .as_ref()
                .map(|data| serde_json::to_string_pretty(data).unwrap_or_else(|_| data.to_string()))
        }),
    }
}

fn cli_tools_usage() -> String {
    format!(
        "Usage: selt tools [--json | --skill [{}] | --install-skill]",
        selt_shared::external_tools::managed_skill_names_joined()
    )
}

fn emit_cli_stdout(text: &str, newline: bool) -> i32 {
    let res = if newline {
        println_stdout_safe(text)
    } else {
        print_stdout_safe(text)
    };
    match res {
        Ok(_) => 0,
        Err(err) => {
            println_stderr_safe(&format!("stdout write failed: {err}"));
            1
        }
    }
}

fn run_cli_tools_subcommand(args: &[String]) -> i32 {
    let mut want_json = false;
    let mut skill_name: Option<String> = None;
    let mut install_skill = false;
    let mut i = 0;
    while i < args.len() {
        let arg = args[i].as_str();
        match arg {
            "--json" => {
                want_json = true;
                i += 1;
            }
            "--skill" => {
                let next = args
                    .get(i + 1)
                    .filter(|s| !s.starts_with('-'))
                    .map(String::as_str);
                if let Some(name) = next {
                    skill_name = Some(name.to_string());
                    i += 2;
                } else {
                    skill_name =
                        Some(selt_shared::external_tools::default_managed_skill_name().to_string());
                    i += 1;
                }
            }
            "--install-skill" => {
                install_skill = true;
                i += 1;
            }
            "-h" | "--help" | "help" => {
                return emit_cli_stdout(&cli_tools_usage(), true);
            }
            other => {
                if let Some(name) = other.strip_prefix("--skill=") {
                    if name.is_empty() {
                        println_stderr_safe(&format!(
                            "Missing skill name for '--skill='\n{}",
                            cli_tools_usage()
                        ));
                        return 2;
                    }
                    skill_name = Some(name.to_string());
                    i += 1;
                } else {
                    println_stderr_safe(&format!(
                        "Unknown flag for 'selt tools': {other}\n{}",
                        cli_tools_usage()
                    ));
                    return 2;
                }
            }
        }
    }
    let selected =
        usize::from(want_json) + usize::from(skill_name.is_some()) + usize::from(install_skill);
    if selected > 1 {
        println_stderr_safe(&format!(
            "Flags --json, --skill, and --install-skill are mutually exclusive\n{}",
            cli_tools_usage()
        ));
        return 2;
    }
    if install_skill {
        let Some(home) = std::env::var_os("HOME")
            .filter(|h| !h.is_empty())
            .map(PathBuf::from)
        else {
            println_stderr_safe("Cannot install skills: HOME environment variable is not set.");
            return 1;
        };
        let mut any_err = false;
        let mut stdout_open = true;
        for (path, outcome) in
            selt_runtime::external_cli::config::sync_all_external_tools_skills(&home)
        {
            match outcome {
                Ok(status) => {
                    if stdout_open {
                        match println_stdout_safe(&format!(
                            "{}: {}",
                            status.as_str(),
                            path.display()
                        )) {
                            Ok(true) => {}
                            Ok(false) => stdout_open = false,
                            Err(err) => {
                                println_stderr_safe(&format!("stdout write failed: {err}"));
                                stdout_open = false;
                                any_err = true;
                            }
                        }
                    }
                }
                Err(err) => {
                    println_stderr_safe(&format!("error ({}): {err}", path.display()));
                    any_err = true;
                }
            }
        }
        return if any_err { 1 } else { 0 };
    }
    if let Some(name) = skill_name {
        let Some(md) = selt_shared::external_tools::render_managed_skill_md(&name) else {
            println_stderr_safe(&format!(
                "Unknown managed skill '{name}'\n{}",
                cli_tools_usage()
            ));
            return 2;
        };
        emit_cli_stdout(&md, false)
    } else if want_json {
        let payload = selt_shared::external_tools::cli_tools_json();
        let rendered =
            serde_json::to_string_pretty(&payload).unwrap_or_else(|_| payload.to_string());
        emit_cli_stdout(&rendered, true)
    } else {
        emit_cli_stdout(&selt_shared::external_tools::format_cli_tools_text(), true)
    }
}

/// If the process was invoked as a `selt` CLI subcommand (`open`, `verify`, `preview`,
/// `attention`, `board`, `sessions`, `tools`), dispatch it and return the exit code.
/// Returns `None` when the process should launch the Rune desktop GUI normally.
pub(crate) fn maybe_run_cli_subcommand() -> Option<i32> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("mcp-bridge") => return Some(selt_agent::mcp::bridge::run_mcp_bridge()),
        Some("tools") => return Some(run_cli_tools_subcommand(&args[1..])),
        Some("-h" | "--help" | "help") => {
            return Some(emit_cli_stdout(CLI_USAGE, true));
        }
        Some("-V" | "--version") => {
            return Some(emit_cli_stdout(
                &format!("selt {}", env!("CARGO_PKG_VERSION")),
                true,
            ));
        }
        _ => {}
    }
    let parsed = parse_cli_subcommand(&args)?;
    let command = match parsed {
        Ok(c) => c,
        Err(usage) => {
            println_stderr_safe(&usage);
            return Some(2);
        }
    };
    let (command, want_json) =
        match prepare_cli_command_with_env(command, |k| std::env::var(k).ok()) {
            Ok(pair) => pair,
            Err(err) => {
                println_stderr_safe(&err);
                return Some(1);
            }
        };
    let cmd_type = command
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let data_dir = crate::app::default_data_dir();
    let Some((sock, token)) = discover_cli_control(Some(&data_dir)) else {
        println_stderr_safe("Selt desktop is not running (no CLI control socket found).");
        return Some(1);
    };
    let is_long_wait = (cmd_type == "preview"
        && command.get("action").and_then(Value::as_str) == Some("handoff"))
        || (cmd_type == "verify" && command.get("wait").and_then(Value::as_bool) == Some(true));
    let timeout = if is_long_wait {
        Duration::from_secs(300)
    } else if cmd_type == "preview" && command.get("action").and_then(Value::as_str) == Some("wait")
    {
        let ms = command.get("ms").and_then(Value::as_u64).unwrap_or(0);
        let timeout_ms = command
            .get("timeoutMs")
            .or_else(|| command.get("timeout_ms"))
            .and_then(Value::as_u64)
            .unwrap_or(0);
        Duration::from_millis(ms.max(timeout_ms).min(60_000) + 11_000).max(Duration::from_secs(30))
    } else if cmd_type == "preview"
        && command.get("action").and_then(Value::as_str) == Some("batch")
    {
        Duration::from_millis(BATCH_CLI_SERVER_TIMEOUT_MS)
    } else {
        Duration::from_secs(25)
    };
    match send_cli_command(&sock, &token, &command, timeout) {
        Ok(resp) => {
            let mut stdout_err = false;
            if let Some(out) = format_cli_response_output(&cmd_type, want_json, &resp)
                && let Err(err) = println_stdout_safe(&out)
            {
                println_stderr_safe(&format!("stdout write failed: {err}"));
                stdout_err = true;
            }
            if let Some(err) = &resp.error {
                println_stderr_safe(err);
            }
            Some(if resp.exit_code != 0 {
                resp.exit_code
            } else if stdout_err {
                1
            } else {
                0
            })
        }
        Err(err) => {
            println_stderr_safe(&err);
            Some(1)
        }
    }
}

fn parse_viewport(raw: Option<&str>) -> Option<WebPreviewViewport> {
    match raw? {
        "desktop" => Some(WebPreviewViewport::Desktop),
        "tablet" => Some(WebPreviewViewport::Tablet),
        "mobile" => Some(WebPreviewViewport::Mobile),
        _ => None,
    }
}

fn parse_get_property(raw: Option<&str>) -> Option<PreviewGetProperty> {
    match raw? {
        "text" => Some(PreviewGetProperty::Text),
        "html" => Some(PreviewGetProperty::Html),
        "value" => Some(PreviewGetProperty::Value),
        "title" => Some(PreviewGetProperty::Title),
        "url" => Some(PreviewGetProperty::Url),
        _ => None,
    }
}

fn parse_scroll_dir(raw: Option<&str>) -> Option<PreviewScrollDirection> {
    match raw? {
        "up" => Some(PreviewScrollDirection::Up),
        "down" => Some(PreviewScrollDirection::Down),
        "left" => Some(PreviewScrollDirection::Left),
        "right" => Some(PreviewScrollDirection::Right),
        "top" => Some(PreviewScrollDirection::Top),
        "bottom" => Some(PreviewScrollDirection::Bottom),
        _ => None,
    }
}

fn parse_log_kind(raw: Option<&str>) -> PreviewLogKind {
    match raw {
        Some("console") => PreviewLogKind::Console,
        Some("network") => PreviewLogKind::Network,
        Some("errors") => PreviewLogKind::Errors,
        _ => PreviewLogKind::All,
    }
}

fn parse_mouse_button(raw: Option<&str>) -> Option<PreviewMouseButton> {
    match raw?.trim().to_ascii_lowercase().as_str() {
        "left" => Some(PreviewMouseButton::Left),
        "middle" => Some(PreviewMouseButton::Middle),
        "right" => Some(PreviewMouseButton::Right),
        _ => None,
    }
}

fn parse_rect_value(val: Option<&Value>) -> Result<Option<WebPreviewRect>, String> {
    let Some(v) = val else {
        return Ok(None);
    };
    if v.is_null() {
        return Ok(None);
    }
    let obj = v
        .as_object()
        .ok_or_else(|| "rect must be an object with x, y, width, height".to_string())?;
    let x = obj
        .get("x")
        .and_then(Value::as_i64)
        .and_then(|n| i32::try_from(n).ok())
        .ok_or_else(|| "rect.x must be an integer".to_string())?;
    let y = obj
        .get("y")
        .and_then(Value::as_i64)
        .and_then(|n| i32::try_from(n).ok())
        .ok_or_else(|| "rect.y must be an integer".to_string())?;
    let width = obj
        .get("width")
        .and_then(Value::as_u64)
        .and_then(|n| u32::try_from(n).ok())
        .filter(|&w| w > 0)
        .ok_or_else(|| "rect.width must be a positive integer".to_string())?;
    let height = obj
        .get("height")
        .and_then(Value::as_u64)
        .and_then(|n| u32::try_from(n).ok())
        .filter(|&h| h > 0)
        .ok_or_else(|| "rect.height must be a positive integer".to_string())?;
    Ok(Some(WebPreviewRect {
        x,
        y,
        width,
        height,
    }))
}

fn json_to_preview_request(cmd: &Value, project_id: &str) -> Result<PreviewAgentRequest, String> {
    let action = cmd
        .get("action")
        .and_then(Value::as_str)
        .ok_or_else(|| "preview command missing action".to_string())?;
    let preview_id = cmd
        .get("previewId")
        .or_else(|| cmd.get("preview_id"))
        .and_then(Value::as_str)
        .map(ToString::to_string);
    let selector = cmd
        .get("selector")
        .and_then(Value::as_str)
        .map(ToString::to_string);
    let clear_errors = cmd
        .get("clearErrors")
        .or_else(|| cmd.get("clear_errors"))
        .and_then(Value::as_bool)
        .unwrap_or(false);

    Ok(match action {
        "open" => PreviewAgentRequest::Open {
            url: cmd
                .get("url")
                .and_then(Value::as_str)
                .ok_or_else(|| "url is required for open".to_string())?
                .to_string(),
            preview_id,
            project_id: Some(project_id.to_string()),
            clear_errors,
            new_tab: cmd
                .get("newTab")
                .or_else(|| cmd.get("new_tab"))
                .and_then(Value::as_bool)
                .unwrap_or(false),
        },
        "reload" => PreviewAgentRequest::Reload {
            preview_id,
            clear_errors,
        },
        "status" => PreviewAgentRequest::Status {
            preview_id,
            clear_errors,
        },
        "screenshot" => {
            let rect = parse_rect_value(cmd.get("rect"))?;
            let full_scale = cmd
                .get("full_scale")
                .or_else(|| cmd.get("fullScale"))
                .and_then(Value::as_bool)
                .unwrap_or(rect.is_some());
            PreviewAgentRequest::Screenshot {
                selector,
                rect,
                format: match cmd.get("format").and_then(Value::as_str) {
                    Some("jpeg" | "jpg") => Some(ScreenshotFormat::Jpeg),
                    Some("png") => Some(ScreenshotFormat::Png),
                    _ => None,
                },
                preview_id,
                full_scale,
            }
        }
        "viewport" => PreviewAgentRequest::Viewport {
            viewport: parse_viewport(cmd.get("viewport").and_then(Value::as_str))
                .ok_or_else(|| "invalid viewport".to_string())?,
            preview_id,
        },
        "close" => PreviewAgentRequest::Close {
            preview_id,
            all: cmd.get("all").and_then(Value::as_bool).unwrap_or(false),
        },
        "snapshot" => PreviewAgentRequest::Snapshot {
            interactive: cmd
                .get("interactive")
                .and_then(Value::as_bool)
                .unwrap_or(true),
            compact: cmd.get("compact").and_then(Value::as_bool).unwrap_or(true),
            urls: cmd.get("urls").and_then(Value::as_bool).unwrap_or(false),
            selector,
            delta_since_last: cmd
                .get("deltaSinceLast")
                .or_else(|| cmd.get("delta_since_last"))
                .and_then(Value::as_bool)
                .unwrap_or(false),
            preview_id,
        },
        "click" => {
            let x = cmd
                .get("x")
                .and_then(Value::as_i64)
                .and_then(|n| i32::try_from(n).ok());
            let y = cmd
                .get("y")
                .and_then(Value::as_i64)
                .and_then(|n| i32::try_from(n).ok());
            let has_sel = selector.as_deref().is_some_and(|s| !s.trim().is_empty());
            let has_xy = x.is_some() || y.is_some();
            if has_sel && has_xy {
                return Err("click accepts either selector or (x, y), not both".to_string());
            }
            if x.is_some() != y.is_some() {
                return Err("click requires both x and y coordinates".to_string());
            }
            if !has_sel && !has_xy {
                return Err("click requires either selector or both x and y".to_string());
            }
            let button = match cmd.get("button").and_then(Value::as_str) {
                Some(raw) => Some(
                    parse_mouse_button(Some(raw))
                        .ok_or_else(|| format!("invalid mouse button: {raw}"))?,
                ),
                None => None,
            };
            let clicks = cmd
                .get("clicks")
                .and_then(Value::as_u64)
                .and_then(|n| u32::try_from(n).ok())
                .map(|c| c.clamp(1, 3));
            PreviewAgentRequest::Click {
                selector: has_sel.then_some(selector).flatten(),
                x,
                y,
                button,
                clicks,
                preview_id,
            }
        }
        "drag" => {
            let from_x = cmd
                .get("fromX")
                .or_else(|| cmd.get("from_x"))
                .and_then(Value::as_i64)
                .and_then(|n| i32::try_from(n).ok())
                .ok_or_else(|| "from_x is required for drag".to_string())?;
            let from_y = cmd
                .get("fromY")
                .or_else(|| cmd.get("from_y"))
                .and_then(Value::as_i64)
                .and_then(|n| i32::try_from(n).ok())
                .ok_or_else(|| "from_y is required for drag".to_string())?;
            let to_x = cmd
                .get("toX")
                .or_else(|| cmd.get("to_x"))
                .and_then(Value::as_i64)
                .and_then(|n| i32::try_from(n).ok())
                .ok_or_else(|| "to_x is required for drag".to_string())?;
            let to_y = cmd
                .get("toY")
                .or_else(|| cmd.get("to_y"))
                .and_then(Value::as_i64)
                .and_then(|n| i32::try_from(n).ok())
                .ok_or_else(|| "to_y is required for drag".to_string())?;
            let steps = cmd
                .get("steps")
                .or_else(|| cmd.get("drag_steps"))
                .or_else(|| cmd.get("dragSteps"))
                .and_then(Value::as_u64)
                .and_then(|n| u8::try_from(n).ok());
            PreviewAgentRequest::Drag {
                from_x,
                from_y,
                to_x,
                to_y,
                steps,
                preview_id,
            }
        }
        "batch" => {
            fn check_no_vaulted_secrets(steps: &[PreviewBatchStep]) -> Result<(), String> {
                for step in steps {
                    match step {
                        PreviewBatchStep::Fill { text, .. }
                        | PreviewBatchStep::Type { text, .. }
                            if text.contains("{{secret:") =>
                        {
                            return Err(
                                "Vaulted {{secret:...}} handles are not allowed inside batch steps"
                                    .to_string(),
                            );
                        }
                        PreviewBatchStep::IfPresent { then, .. } => {
                            check_no_vaulted_secrets(then)?;
                        }
                        _ => {}
                    }
                }
                Ok(())
            }
            let raw_steps = cmd
                .get("steps")
                .ok_or_else(|| "steps is required for batch".to_string())?;
            let steps: Vec<PreviewBatchStep> = serde_json::from_value(raw_steps.clone())
                .map_err(|e| format!("Invalid batch steps: {e}"))?;
            validate_preview_batch_steps(&steps)?;
            check_no_vaulted_secrets(&steps)?;
            let observe = match cmd.get("observe").and_then(Value::as_str) {
                Some(raw) => ComputerObserveMode::parse(raw)
                    .ok_or_else(|| format!("Invalid observe mode: {raw}"))?,
                None => ComputerObserveMode::default(),
            };
            PreviewAgentRequest::Batch {
                steps,
                stop_on_navigation: cmd
                    .get("stopOnNavigation")
                    .or_else(|| cmd.get("stop_on_navigation"))
                    .and_then(Value::as_bool)
                    .unwrap_or(true),
                stop_on_dialog: cmd
                    .get("stopOnDialog")
                    .or_else(|| cmd.get("stop_on_dialog"))
                    .and_then(Value::as_bool)
                    .unwrap_or(true),
                stop_on_popup: cmd
                    .get("stopOnPopup")
                    .or_else(|| cmd.get("stop_on_popup"))
                    .and_then(Value::as_bool)
                    .unwrap_or(true),
                abort_on_no_effect: cmd
                    .get("abortOnNoEffect")
                    .or_else(|| cmd.get("abort_on_no_effect"))
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
                observe,
                preview_id,
            }
        }
        "fill" => PreviewAgentRequest::Fill {
            selector: selector.ok_or_else(|| "selector is required".to_string())?,
            text: cmd
                .get("text")
                .and_then(Value::as_str)
                .ok_or_else(|| "text is required".to_string())?
                .to_string(),
            preview_id,
        },
        "type" => PreviewAgentRequest::Type {
            selector: selector.ok_or_else(|| "selector is required".to_string())?,
            text: cmd
                .get("text")
                .and_then(Value::as_str)
                .ok_or_else(|| "text is required".to_string())?
                .to_string(),
            preview_id,
        },
        "press" => {
            let key = cmd
                .get("key")
                .and_then(Value::as_str)
                .ok_or_else(|| "key is required".to_string())?
                .to_string();
            PreviewAgentRequest::Press {
                key,
                selector,
                preview_id,
            }
        }
        "wait" => PreviewAgentRequest::Wait {
            ms: cmd.get("ms").and_then(Value::as_u64),
            selector,
            text: cmd
                .get("text")
                .and_then(Value::as_str)
                .map(ToString::to_string),
            preview_id,
            timeout_ms: cmd
                .get("timeout_ms")
                .or_else(|| cmd.get("timeoutMs"))
                .and_then(Value::as_u64),
            state: cmd
                .get("state")
                .and_then(Value::as_str)
                .map(ToString::to_string),
            url_contains: cmd
                .get("url_contains")
                .or_else(|| cmd.get("urlContains"))
                .and_then(Value::as_str)
                .map(ToString::to_string),
        },
        "select_option" => PreviewAgentRequest::SelectOption {
            selector: selector.ok_or_else(|| "selector is required".to_string())?,
            value: cmd
                .get("value")
                .and_then(Value::as_str)
                .map(ToString::to_string),
            label: cmd
                .get("label")
                .and_then(Value::as_str)
                .map(ToString::to_string),
            preview_id,
        },
        "get" => PreviewAgentRequest::Get {
            property: parse_get_property(cmd.get("property").and_then(Value::as_str))
                .ok_or_else(|| "property is required".to_string())?,
            selector,
            preview_id,
        },
        "scroll" => PreviewAgentRequest::Scroll {
            direction: parse_scroll_dir(cmd.get("direction").and_then(Value::as_str)),
            amount: cmd
                .get("amount")
                .and_then(Value::as_i64)
                .and_then(|v| i32::try_from(v).ok()),
            selector,
            preview_id,
        },
        "hover" => {
            let x = cmd
                .get("x")
                .and_then(Value::as_i64)
                .and_then(|n| i32::try_from(n).ok());
            let y = cmd
                .get("y")
                .and_then(Value::as_i64)
                .and_then(|n| i32::try_from(n).ok());
            let has_sel = selector.as_deref().is_some_and(|s| !s.trim().is_empty());
            let has_xy = x.is_some() || y.is_some();
            if has_sel && has_xy {
                return Err("hover accepts either selector or (x, y), not both".to_string());
            }
            if x.is_some() != y.is_some() {
                return Err("hover requires both x and y coordinates".to_string());
            }
            if !has_sel && !has_xy {
                return Err("hover requires either selector or both x and y".to_string());
            }
            PreviewAgentRequest::Hover {
                selector: has_sel.then_some(selector).flatten(),
                x,
                y,
                preview_id,
            }
        }
        "back" => PreviewAgentRequest::Back { preview_id },
        "forward" => PreviewAgentRequest::Forward { preview_id },
        "logs" => PreviewAgentRequest::Logs {
            kind: parse_log_kind(cmd.get("kind").and_then(Value::as_str)),
            clear: cmd.get("clear").and_then(Value::as_bool).unwrap_or(false),
            preview_id,
        },
        "handoff" => PreviewAgentRequest::Handoff {
            reason: cmd
                .get("reason")
                .and_then(Value::as_str)
                .ok_or_else(|| "reason is required".to_string())?
                .to_string(),
            preview_id,
        },
        other => return Err(format!("Unsupported preview action: {other}")),
    })
}

impl AppState {
    pub(crate) fn ensure_cli_server(&mut self) {
        if self.cli_server.is_some() {
            return;
        }
        static CLI_SOCK_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        let data_dir = self.workspace.data_dir().to_path_buf();
        let seq = CLI_SOCK_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let candidate = data_dir.join(format!("selt-cli-{}-{seq}.sock", std::process::id()));
        // macOS Unix socket paths are limited to 104 bytes (`sun_path`); fall back to `/tmp` when needed.
        let sock = if candidate.to_string_lossy().len() <= 96 {
            candidate
        } else {
            PathBuf::from(format!("/tmp/selt-cli-{}-{seq}.sock", std::process::id()))
        };
        let waker = self.bg_wake.clone();
        if let Ok(srv) = CliControlServer::bind(sock, Some(&data_dir), waker) {
            self.cli_server = Some(srv);
        }
    }

    pub(crate) fn cli_env_vars(&mut self) -> Vec<(String, String)> {
        let project_key = self.active_project_key();
        self.cli_env_vars_for_project(&project_key)
    }

    pub(crate) fn cli_env_vars_for_project(&mut self, project_key: &str) -> Vec<(String, String)> {
        self.ensure_cli_server();
        let Some(ref srv) = self.cli_server else {
            return Vec::new();
        };
        vec![
            (
                "SELT_CLI_SOCK".to_string(),
                srv.socket_path().to_string_lossy().into_owned(),
            ),
            ("SELT_CLI_TOKEN".to_string(), srv.token().to_string()),
            ("SELT_PROJECT_KEY".to_string(), project_key.to_string()),
        ]
    }

    pub(crate) fn shell_hook_and_cli_env(&mut self) -> Vec<(String, String)> {
        let mut env = self.cli_env_vars();
        let (next_id, next_gen) = self.terminals.next_tab_meta();
        if let Some(srv) = &self.hook_server {
            let token = srv.issue_isolated(&next_id, next_gen);
            env.push((
                "SELT_EXTERNAL_HOOK_SOCKET".to_string(),
                srv.socket_path().to_string_lossy().into_owned(),
            ));
            env.push(("SELT_EXTERNAL_HOOK_TOKEN".to_string(), token));
            env.push(("SELT_TERMINAL_GENERATION".to_string(), next_gen.to_string()));
        }
        env
    }

    pub(crate) fn spawn_default_shell(&mut self, cwd: PathBuf) {
        let env = self.shell_hook_and_cli_env();
        let _ = self.terminals.spawn_shell_path_with_env(
            cwd,
            selt_runtime::terminal::default_shell(),
            env,
        );
    }

    pub(crate) fn resolve_preview_handoff_action(
        &mut self,
        preview_id: &str,
        decision: HandoffDecision,
    ) {
        let proj_id = self
            .previews
            .session_by_id(preview_id)
            .map(|s| s.state.project_id.clone())
            .unwrap_or_else(|| self.active_project_key());
        if let Err(err) = self.previews.resolve_handoff(preview_id, decision) {
            self.push_toast(crate::notifications::ToastTone::Error, err);
        }
        if let Some(waiters) = self.pending_cli_handoffs.remove(preview_id) {
            let label = match decision {
                HandoffDecision::Continue => "continue",
                HandoffDecision::Cancel => "cancel",
            };
            let open_tabs = self.previews.open_tabs_json_for_project(&proj_id);
            for (_, tx) in waiters {
                let _ = tx.send(CliControlResponse::ok_data(json!({
                    "previewId": preview_id,
                    "decision": label,
                    "openTabs": open_tabs,
                })));
            }
        }
        self.sync_attention_and_notifications();
    }

    pub(crate) fn resolve_cli_verify_waiters(&mut self, terminal_id: &str) {
        let info = self.verify.info_for(terminal_id);
        if !info.state.is_terminal_result() {
            return;
        }
        let mut remaining = Vec::new();
        for (tid, want_json, tx) in std::mem::take(&mut self.checks_ui.pending_cli_verifies) {
            if tid != terminal_id {
                remaining.push((tid, want_json, tx));
                continue;
            }
            let ok = info.state == selt_runtime::verify::VerifyState::Pass;
            let data = serde_json::to_value(&info).ok();
            let resp = if want_json {
                CliControlResponse {
                    ok,
                    exit_code: if ok { 0 } else { 1 },
                    message: None,
                    error: (!ok).then(|| {
                        info.summary
                            .clone()
                            .unwrap_or_else(|| "Verify failed".into())
                    }),
                    data,
                }
            } else {
                CliControlResponse {
                    ok,
                    exit_code: if ok { 0 } else { 1 },
                    message: Some(
                        info.summary
                            .clone()
                            .unwrap_or_else(|| info.state.label().into()),
                    ),
                    error: (!ok).then(|| {
                        info.summary
                            .clone()
                            .unwrap_or_else(|| "Verify failed".into())
                    }),
                    data,
                }
            };
            let _ = tx.send(resp);
        }
        self.checks_ui.pending_cli_verifies = remaining;
    }

    pub(crate) fn poll_cli_commands(&mut self) -> bool {
        let pending: Vec<PendingCliCommand> = self
            .cli_server
            .as_ref()
            .map(CliControlServer::drain)
            .unwrap_or_default();
        if pending.is_empty() {
            return false;
        }
        for item in pending {
            self.handle_cli_command(item);
        }
        true
    }

    pub(crate) fn handle_cli_command(&mut self, pending: PendingCliCommand) {
        let kind = pending
            .command
            .get("type")
            .and_then(Value::as_str)
            .or_else(|| {
                pending
                    .command
                    .get("cmd")
                    .and_then(Value::as_str)
                    .filter(|s| *s == "cancel_handoff")
            })
            .unwrap_or("");
        match kind {
            "open" => {
                let Some(raw) = pending.command.get("path").and_then(Value::as_str) else {
                    let _ = pending
                        .reply_tx
                        .send(CliControlResponse::err("open requires path"));
                    return;
                };
                let line = pending
                    .command
                    .get("line")
                    .and_then(Value::as_u64)
                    .map(|n| n as usize);
                let col = pending
                    .command
                    .get("col")
                    .and_then(Value::as_u64)
                    .map(|n| n as usize)
                    .unwrap_or(1);
                let no_focus = pending
                    .command
                    .get("noFocus")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let target = PathBuf::from(raw);
                if target.is_dir() {
                    match self.open_project_dir(&target) {
                        Ok(()) => {
                            crate::terminal_chooser::sync_terminals_for_active_project(self);
                            let _ = pending.reply_tx.send(CliControlResponse::ok_msg(
                                format!("Opened project {}", target.display()),
                                None,
                            ));
                        }
                        Err(e) => {
                            let _ = pending.reply_tx.send(CliControlResponse::err(e));
                        }
                    }
                } else if target.is_file() {
                    if self.open_path_with_focus(&target, false, !no_focus) {
                        if let Some(l) = line {
                            self.editor.goto_line_col(l, col);
                        }
                        let _ = pending.reply_tx.send(CliControlResponse::ok_msg(
                            format!("Opened {}", target.display()),
                            None,
                        ));
                    } else {
                        let _ = pending
                            .reply_tx
                            .send(CliControlResponse::err("Cannot open path"));
                    }
                } else {
                    let _ = pending.reply_tx.send(CliControlResponse::err(format!(
                        "Path not found: {}",
                        target.display()
                    )));
                }
            }
            "verify" => {
                let wait = pending
                    .command
                    .get("wait")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let want_json = pending
                    .command
                    .get("json")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                self.run_verify_for_active_terminal();
                if wait
                    && let Some(tid) = self.terminals.active_tab().map(|t| t.id.clone())
                    && self.verify.info_for(&tid).state
                        == selt_runtime::verify::VerifyState::Running
                {
                    self.checks_ui
                        .pending_cli_verifies
                        .push((tid, want_json, pending.reply_tx));
                } else {
                    let info = self
                        .terminals
                        .active_tab()
                        .map(|t| self.verify.info_for(&t.id));
                    let data = info.as_ref().and_then(|i| serde_json::to_value(i).ok());
                    let resp = if want_json {
                        CliControlResponse::ok_data(data.unwrap_or_else(|| json!({})))
                    } else {
                        CliControlResponse::ok_msg("Started Verify check", data)
                    };
                    let _ = pending.reply_tx.send(resp);
                }
            }
            "attention" => {
                let items: Vec<Value> = collect_attention_entries(self)
                    .into_iter()
                    .map(|e| {
                        let kind = match e.kind {
                            crate::notifications::AttentionKind::Blocked => "blocked",
                            crate::notifications::AttentionKind::RunFailed => "run_failed",
                            crate::notifications::AttentionKind::SubagentApproval => {
                                "subagent_approval"
                            }
                            crate::notifications::AttentionKind::PreviewHandoff => {
                                "preview_handoff"
                            }
                            crate::notifications::AttentionKind::VerifyFailed => "verify_failed",
                            crate::notifications::AttentionKind::PlanAttention => "plan",
                            crate::notifications::AttentionKind::MissedSchedule => {
                                "missed_schedule"
                            }
                        };
                        json!({
                            "project": e.project_name,
                            "terminalId": e.terminal_id,
                            "kind": kind,
                            "summary": e.summary,
                        })
                    })
                    .collect();
                let count = items.len();
                let _ = pending.reply_tx.send(CliControlResponse::ok_msg(
                    format!("{count} attention item(s)"),
                    Some(Value::Array(items)),
                ));
            }
            "preview" => {
                if self.bg_clear_browser_data.is_some() {
                    let _ = pending.reply_tx.send(CliControlResponse::err(
                        "Web Preview is clearing browser data; retry in a moment",
                    ));
                    return;
                }
                let active_project = self.active_project_key();
                let target_project = pending
                    .command
                    .get("projectId")
                    .or_else(|| pending.command.get("project_id"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(canonicalize_project_key)
                    .unwrap_or_else(|| active_project.clone());
                let mut req = match json_to_preview_request(&pending.command, &target_project) {
                    Ok(r) => r,
                    Err(e) => {
                        let _ = pending.reply_tx.send(CliControlResponse::err(e));
                        return;
                    }
                };
                let is_handoff = matches!(req, PreviewAgentRequest::Handoff { .. });
                let is_close = matches!(req, PreviewAgentRequest::Close { .. });
                let is_open = matches!(req, PreviewAgentRequest::Open { .. });
                let expected_origin = pending
                    .command
                    .get("expectedOrigin")
                    .or_else(|| pending.command.get("expected_origin"))
                    .and_then(Value::as_str)
                    .map(ToString::to_string);
                let terminal_id = pending
                    .command
                    .get("terminalId")
                    .or_else(|| pending.command.get("terminal_id"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToString::to_string);
                let is_external_cli_caller =
                    pending.command.get("mcpBridge").and_then(Value::as_bool) == Some(true)
                        || pending.command.get("externalCli").and_then(Value::as_bool)
                            == Some(true)
                        || terminal_id.as_deref().is_some_and(|tid| {
                            self.terminals.tabs.iter().any(|tab| {
                                tab.id == tid
                                    && matches!(
                                        tab.kind,
                                        selt_terminal::state::TerminalTabKind::ExternalCli { .. }
                                    )
                            })
                        });
                let mut effective_expected_origin = expected_origin;
                if is_external_cli_caller {
                    if matches!(
                        &req,
                        PreviewAgentRequest::Fill { text, .. }
                            | PreviewAgentRequest::Type { text, .. }
                            if text.contains("{{secret:")
                    ) {
                        let _ = pending.reply_tx.send(CliControlResponse::err(
                            "Vaulted {{secret:...}} handles are not supported for external CLI preview calls.",
                        ));
                        return;
                    }
                    let target_origins = self.previews.target_origins_for_request(
                        &req,
                        Some(&target_project),
                        terminal_id.as_deref(),
                    );
                    if effective_expected_origin.is_none()
                        && !is_open
                        && !is_close
                        && let Some((origin, _)) = target_origins.first()
                    {
                        effective_expected_origin = Some(origin.clone());
                    }
                }
                // Resolve `{{secret:sec_...}}` handles blindly inside Fill / Type before CEF sees them.
                match &mut req {
                    PreviewAgentRequest::Fill { text, .. }
                    | PreviewAgentRequest::Type { text, .. }
                        if text.contains("{{secret:") =>
                    {
                        match self.secret_vault.resolve_tokens(text) {
                            Ok((resolved, _)) => *text = resolved,
                            Err(err) => {
                                let _ = pending.reply_tx.send(CliControlResponse::err(err));
                                return;
                            }
                        }
                    }
                    _ => {}
                }
                let handoff_request_id = pending
                    .command
                    .get("handoffRequestId")
                    .or_else(|| pending.command.get("handoff_request_id"))
                    .and_then(Value::as_u64);
                if self.bg_wake.is_some() {
                    match self.previews.submit_agent_rpc(
                        req,
                        Some(&target_project),
                        effective_expected_origin.as_deref(),
                        terminal_id.as_deref(),
                    ) {
                        Ok(rpc_id) => {
                            self.bg_preview_rpc.insert(
                                rpc_id,
                                PendingPreviewRpc::Agent {
                                    target_project,
                                    is_handoff,
                                    is_close,
                                    is_open,
                                    terminal_id,
                                    handoff_request_id,
                                    reply_tx: pending.reply_tx,
                                },
                            );
                        }
                        Err(resp) => {
                            self.finish_agent_preview_response(
                                &target_project,
                                is_handoff,
                                is_close,
                                is_open,
                                terminal_id.as_deref(),
                                handoff_request_id,
                                resp,
                                pending.reply_tx,
                            );
                        }
                    }
                    return;
                }
                let resp = self.previews.handle_agent_request_with_context(
                    req,
                    Some(&target_project),
                    effective_expected_origin.as_deref(),
                    terminal_id.as_deref(),
                );
                self.finish_agent_preview_response(
                    &target_project,
                    is_handoff,
                    is_close,
                    is_open,
                    terminal_id.as_deref(),
                    handoff_request_id,
                    resp,
                    pending.reply_tx,
                );
            }
            "cancel_handoff" => {
                let preview_id = pending
                    .command
                    .get("previewId")
                    .or_else(|| pending.command.get("preview_id"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                let handoff_request_id = pending
                    .command
                    .get("handoffRequestId")
                    .or_else(|| pending.command.get("handoff_request_id"))
                    .and_then(Value::as_u64);
                let reason = pending
                    .command
                    .get("reason")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("handoff client disconnected");
                if let Some(req_id) = handoff_request_id {
                    let target_pid = preview_id.map(ToString::to_string).or_else(|| {
                        self.pending_cli_handoffs.iter().find_map(|(pid, waiters)| {
                            waiters
                                .iter()
                                .any(|(id, _)| *id == Some(req_id))
                                .then(|| pid.clone())
                        })
                    });
                    if let Some(pid) = target_pid {
                        let mut cancelled = Vec::new();
                        let mut became_empty = false;
                        if let Some(waiters) = self.pending_cli_handoffs.get_mut(&pid) {
                            let mut keep = Vec::with_capacity(waiters.len());
                            for (id, tx) in waiters.drain(..) {
                                if id == Some(req_id) {
                                    cancelled.push(tx);
                                } else {
                                    keep.push((id, tx));
                                }
                            }
                            *waiters = keep;
                            if waiters.is_empty() {
                                self.pending_cli_handoffs.remove(&pid);
                                became_empty = true;
                            }
                        }
                        if !cancelled.is_empty() {
                            let proj_id = self
                                .previews
                                .session_by_id(&pid)
                                .map(|s| s.state.project_id.clone())
                                .unwrap_or_else(|| self.active_project_key());
                            let open_tabs = self.previews.open_tabs_json_for_project(&proj_id);
                            for tx in cancelled {
                                let _ = tx.send(CliControlResponse::ok_data(json!({
                                    "previewId": pid,
                                    "decision": "cancel",
                                    "reason": reason,
                                    "openTabs": open_tabs,
                                })));
                            }
                        }
                        if became_empty {
                            self.previews.cancel_handoff_for_preview(&pid);
                        }
                    }
                } else if let Some(pid) = preview_id {
                    if let Some(waiters) = self.pending_cli_handoffs.remove(pid) {
                        let proj_id = self
                            .previews
                            .session_by_id(pid)
                            .map(|s| s.state.project_id.clone())
                            .unwrap_or_else(|| self.active_project_key());
                        let open_tabs = self.previews.open_tabs_json_for_project(&proj_id);
                        for (_, tx) in waiters {
                            let _ = tx.send(CliControlResponse::ok_data(json!({
                                "previewId": pid,
                                "decision": "cancel",
                                "reason": reason,
                                "openTabs": open_tabs,
                            })));
                        }
                    }
                    self.previews.cancel_handoff_for_preview(pid);
                }
                let _ = pending
                    .reply_tx
                    .send(CliControlResponse::ok_msg("ok", None));
            }
            "handoff" => {
                let prompt = pending
                    .command
                    .get("prompt")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .unwrap_or("");
                if prompt.is_empty() {
                    let _ = pending
                        .reply_tx
                        .send(CliControlResponse::err("handoff requires non-empty prompt"));
                    return;
                }
                if prompt.contains('\0') {
                    let _ = pending.reply_tx.send(CliControlResponse::err(
                        "handoff prompt must not contain NUL bytes",
                    ));
                    return;
                }
                if prompt.len() > 65_536 {
                    let _ = pending
                        .reply_tx
                        .send(CliControlResponse::err("handoff prompt exceeds 64 KiB cap"));
                    return;
                }
                let target = pending
                    .command
                    .get("target")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("agent")
                    .to_ascii_lowercase();
                let provider = pending
                    .command
                    .get("provider")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToString::to_string);
                let model = pending
                    .command
                    .get("model")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToString::to_string);
                let effort = pending
                    .command
                    .get("effort")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToString::to_string);
                let title = pending
                    .command
                    .get("title")
                    .and_then(Value::as_str)
                    .map(|s| {
                        s.chars()
                            .filter(|c| !c.is_control())
                            .collect::<String>()
                            .split_whitespace()
                            .collect::<Vec<_>>()
                            .join(" ")
                    })
                    .filter(|s| !s.is_empty());
                let focus = pending
                    .command
                    .get("focus")
                    .and_then(Value::as_bool)
                    .unwrap_or(true);
                let cwd_from_cmd = pending
                    .command
                    .get("cwd")
                    .and_then(Value::as_str)
                    .map(PathBuf::from)
                    .and_then(|p| std::fs::canonicalize(p).ok())
                    .filter(|p| p.is_dir());
                let source_tid = ["sourceTerminalId", "source_terminal_id", "terminalId"]
                    .into_iter()
                    .find_map(|k| {
                        pending
                            .command
                            .get(k)
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                    })
                    .map(ToString::to_string);
                if source_tid
                    .as_deref()
                    .is_some_and(|stid| self.worldlines.is_candidate_terminal(stid))
                {
                    let _ = pending.reply_tx.send(CliControlResponse::err(
                        "Cannot dispatch handoff sessions from an isolated Worldline candidate terminal.",
                    ));
                    return;
                }
                let source_session_id = ["sourceSessionId", "source_session_id"]
                    .into_iter()
                    .find_map(|k| {
                        pending
                            .command
                            .get(k)
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                    })
                    .map(ToString::to_string);
                let notify_parent = pending
                    .command
                    .get("notifyParent")
                    .and_then(Value::as_bool)
                    .unwrap_or(true);
                let explicit_project = ["projectKey", "project_key"]
                    .into_iter()
                    .find_map(|k| {
                        pending
                            .command
                            .get(k)
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                    })
                    .map(ToString::to_string);
                let active_project = self.active_project_key();
                let target_project = source_tid
                    .as_deref()
                    .and_then(|tid| {
                        self.terminals
                            .tabs
                            .iter()
                            .find(|t| t.id == tid)
                            .map(|t| t.project_key.clone())
                    })
                    .or(explicit_project)
                    .or_else(|| {
                        cwd_from_cmd.as_ref().and_then(|c| {
                            self.workspace
                                .projects()
                                .iter()
                                .filter(|p| c.starts_with(&p.root))
                                .max_by_key(|p| p.root.as_os_str().len())
                                .map(|p| p.storage_key.clone())
                        })
                    })
                    .unwrap_or_else(|| active_project.clone());
                let cwd = cwd_from_cmd
                    .or_else(|| {
                        self.workspace
                            .projects()
                            .iter()
                            .find(|p| p.storage_key == target_project)
                            .map(|p| p.root.clone())
                    })
                    .unwrap_or_else(|| self.default_terminal_cwd());
                let is_active_project = target_project == active_project;
                let effective_focus = focus && is_active_project;

                if let Some(ref stid) = source_tid
                    && self.session_handoff_depth(stid, &target_project) >= 1
                {
                    let _ = pending.reply_tx.send(CliControlResponse::err(
                        "Nested handoff sessions are disabled (max depth 1); use spawn_subagent for background parallel workers (works from handoff sessions with path claims and automatic result delivery), or coordinate with sibling tabs via sessions.",
                    ));
                    return;
                }
                const MAX_HANDOFF_PATHS: usize = 8;
                let mut handoff_paths: Vec<String> = Vec::new();
                if let Some(raw_paths) = pending.command.get("paths").and_then(Value::as_array) {
                    if raw_paths.len() > MAX_HANDOFF_PATHS {
                        let _ = pending.reply_tx.send(CliControlResponse::err(format!(
                            "handoff paths accepts at most {MAX_HANDOFF_PATHS} entries"
                        )));
                        return;
                    }
                    for raw in raw_paths {
                        let Some(s) = raw.as_str() else {
                            let _ = pending.reply_tx.send(CliControlResponse::err(
                                "handoff paths entries must be strings",
                            ));
                            return;
                        };
                        match selt_shared::project_claims::normalize_claim_path(s) {
                            Ok(norm) => {
                                if !handoff_paths.contains(&norm) {
                                    handoff_paths.push(norm);
                                }
                            }
                            Err(err) => {
                                let _ = pending.reply_tx.send(CliControlResponse::err(err));
                                return;
                            }
                        }
                    }
                }
                if !handoff_paths.is_empty() {
                    if let Err(err) = self.validate_claim_paths_under_project(
                        &target_project,
                        source_tid.as_deref().unwrap_or(""),
                        &handoff_paths,
                    ) {
                        let msg = match err {
                            selt_runtime::project_claims::AcquireClaimError::Invalid(e) => e,
                            selt_runtime::project_claims::AcquireClaimError::Conflict(c) => {
                                format!(
                                    "Claim conflict on '{}' held by '{}' ({})",
                                    c.path, c.held_by_title, c.held_by_terminal_id
                                )
                            }
                        };
                        let _ = pending.reply_tx.send(CliControlResponse::err(msg));
                        return;
                    }
                    if let Err(err) = self
                        .plan_board_ui
                        .project_claims
                        .check_conflict_for_handoff(
                            &target_project,
                            source_tid.as_deref(),
                            &handoff_paths,
                        )
                    {
                        let msg = match err {
                            selt_runtime::project_claims::AcquireClaimError::Invalid(e) => e,
                            selt_runtime::project_claims::AcquireClaimError::Conflict(c) => {
                                format!(
                                    "Claim conflict on '{}' held by '{}' ({})",
                                    c.path, c.held_by_title, c.held_by_terminal_id
                                )
                            }
                        };
                        let _ = pending.reply_tx.send(CliControlResponse::err(msg));
                        return;
                    }
                }
                let source_tid_for_notify = source_tid.clone();

                if matches!(target.as_str(), "agent" | "selt" | "core") {
                    let (norm_provider, norm_model) = match (provider.clone(), model.clone()) {
                        (None, Some(raw_model)) => {
                            let (p, m) = split_provider_model(&raw_model);
                            (p, Some(m))
                        }
                        other => other,
                    };
                    let (eff_provider, eff_model, eff_effort) = self
                        .resolve_delegated_handoff_overrides(
                            norm_provider,
                            norm_model,
                            effort.clone(),
                            true,
                        );
                    let tab_title = title.clone().or_else(|| {
                        eff_model
                            .as_deref()
                            .map(|m| format!("Agent · {m}"))
                            .or_else(|| Some("Agent · Handoff".to_string()))
                    });
                    match self.spawn_core_agent_handoff(
                        crate::terminal_chooser::CoreAgentHandoffOpts {
                            cwd_override: Some(cwd),
                            project_key_override: Some(target_project.clone()),
                            source_terminal_id: source_tid,
                            source_session_id,
                            notify_parent,
                            provider_override: eff_provider.clone(),
                            model_override: eff_model.clone(),
                            effort_override: eff_effort.clone(),
                            use_delegated_defaults: false,
                            initial_prompt: prompt.to_string(),
                            title_override: tab_title.clone(),
                            focus,
                        },
                    ) {
                        Ok((term_id, session_id)) => {
                            let resolved_title = tab_title.as_deref().unwrap_or("Agent · Handoff");
                            self.finalize_handoff_spawn(
                                &target_project,
                                source_tid_for_notify.as_deref(),
                                &term_id,
                                Some(&session_id),
                                resolved_title,
                                &handoff_paths,
                            );
                            if effective_focus {
                                self.pending_focus_terminal = true;
                            }
                            let _ = pending.reply_tx.send(CliControlResponse::ok_msg(
                                format!("Opened new Selt agent session ({term_id})"),
                                Some(json!({
                                    "target": "agent",
                                    "terminalId": term_id,
                                    "sessionId": session_id,
                                    "projectKey": target_project,
                                    "provider": eff_provider,
                                    "model": eff_model,
                                    "effort": eff_effort,
                                    "title": tab_title,
                                    "focused": effective_focus,
                                    "notifyParent": notify_parent,
                                    "paths": handoff_paths,
                                })),
                            ));
                        }
                        Err(err) => {
                            let _ = pending.reply_tx.send(CliControlResponse::err(err));
                        }
                    }
                } else if let Some(cli) = selt_runtime::external_cli::ExternalCli::from_id(&target)
                {
                    match crate::terminal_chooser::spawn_external_cli_handoff(
                        self,
                        crate::terminal_chooser::ExternalCliHandoff {
                            cwd,
                            project_key_override: Some(target_project.clone()),
                            source_terminal_id: source_tid,
                            source_session_id,
                            notify_parent,
                            cli,
                            prompt,
                            model: model.as_deref(),
                            effort: effort.as_deref(),
                            title_override: title.as_deref(),
                            focus,
                        },
                    ) {
                        Ok(term_id) => {
                            let fallback_title = format!("{} · Handoff", cli.label());
                            let resolved_title = title
                                .as_deref()
                                .map(str::trim)
                                .filter(|s| !s.is_empty())
                                .unwrap_or(&fallback_title);
                            self.finalize_handoff_spawn(
                                &target_project,
                                source_tid_for_notify.as_deref(),
                                &term_id,
                                None,
                                resolved_title,
                                &handoff_paths,
                            );
                            if effective_focus {
                                self.pending_focus_terminal = true;
                            }
                            let _ = pending.reply_tx.send(CliControlResponse::ok_msg(
                                format!("Handed off to {} ({term_id})", cli.label()),
                                Some(json!({
                                    "target": cli.id(),
                                    "terminalId": term_id,
                                    "projectKey": target_project,
                                    "model": model,
                                    "effort": effort,
                                    "title": title,
                                    "focused": effective_focus,
                                    "notifyParent": notify_parent,
                                    "paths": handoff_paths,
                                })),
                            ));
                        }
                        Err(err) => {
                            let _ = pending.reply_tx.send(CliControlResponse::err(err));
                        }
                    }
                } else {
                    let _ = pending.reply_tx.send(CliControlResponse::err(format!(
                        "Unsupported handoff target '{target}'"
                    )));
                }
            }
            "schedule" => {
                let resp = self.handle_cli_schedule_command(&pending.command);
                let _ = pending.reply_tx.send(resp);
            }
            "secret" => {
                self.handle_cli_secret_command(pending);
            }
            "session_send" => {
                self.handle_cli_session_send(pending);
            }
            "session_close" => {
                self.handle_cli_session_close(pending);
            }
            "session_list_live" => {
                self.handle_cli_session_list_live(pending);
            }
            "session_read" => {
                self.handle_cli_session_read(pending);
            }
            "session_search" => {
                self.handle_cli_session_search(pending);
            }
            "plan_board_read" => {
                self.handle_cli_plan_board_read(pending);
            }
            "plan_board_post" => {
                self.handle_cli_plan_board_post(pending);
            }
            "plan_board_delete" => {
                self.handle_cli_plan_board_delete(pending);
            }
            "plan_task_add" => {
                self.handle_cli_plan_task_add(pending);
            }
            "plan_task_claim_next" => {
                self.handle_cli_plan_task_claim_next(pending);
            }
            "plan_task_wait" => {
                self.handle_cli_plan_task_wait(pending);
            }
            "plan_task_claim" => {
                self.handle_cli_plan_task_claim(pending);
            }
            "plan_task_submit_review" => {
                self.handle_cli_plan_task_submit_review(pending);
            }
            "plan_task_complete" => {
                self.handle_cli_plan_task_complete(pending);
            }
            "plan_task_dispatch" => {
                self.handle_cli_plan_task_dispatch(pending);
            }
            "claims_acquire" => {
                self.handle_cli_claims_acquire(pending);
            }
            "claims_release" => {
                self.handle_cli_claims_release(pending);
            }
            "claims_list" => {
                self.handle_cli_claims_list(pending);
            }
            "inbox_read" => {
                self.handle_cli_inbox_read(pending);
            }
            other => {
                let _ = pending.reply_tx.send(CliControlResponse::err(format!(
                    "Unknown CLI command: {other}"
                )));
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn register_spawned_child_claims_and_board_entry(
        &mut self,
        project_key: &str,
        source_tid: Option<&str>,
        child_tid: &str,
        child_sid: Option<&str>,
        resolved_title: &str,
        task_text: Option<&str>,
        paths: &[String],
        claim_reason: &str,
    ) -> bool {
        let mut claims_ok = paths.is_empty();
        if !paths.is_empty()
            && let Ok((_, carved)) = self.acquire_project_claims_for_handoff(
                project_key,
                source_tid,
                child_tid,
                resolved_title,
                paths,
                Some(claim_reason.to_string()),
            )
        {
            claims_ok = true;
            if !carved.is_empty()
                && let Some(ptid) = source_tid
                && let Some(parent_entry) = self
                    .plan_board_ui
                    .board_sessions
                    .iter_mut()
                    .find(|s| s.project_key == project_key && s.terminal_id == ptid)
            {
                parent_entry.paths.retain(|p| !carved.contains(p));
            }
            self.persist_project_claims(project_key);
        }
        let acquired_paths: &[String] = if claims_ok { paths } else { &[] };
        if task_text.is_some() || !acquired_paths.is_empty() {
            if let Some(entry) = self
                .plan_board_ui
                .board_sessions
                .iter_mut()
                .find(|s| s.project_key == project_key && s.terminal_id == child_tid)
            {
                if let Some(tt) = task_text {
                    entry.task_text = Some(tt.to_string());
                }
                for p in acquired_paths {
                    if !entry.paths.contains(p) {
                        entry.paths.push(p.clone());
                    }
                }
            } else {
                let messageable = self
                    .terminals
                    .tabs
                    .iter()
                    .find(|t| t.id == child_tid)
                    .is_some_and(crate::session_messaging::tab_can_receive_inbox);
                self.plan_board_ui.board_sessions.push(
                    selt_runtime::plan_board::BoardSessionEntry {
                        terminal_id: child_tid.to_string(),
                        project_key: project_key.to_string(),
                        session_id: child_sid.map(ToString::to_string),
                        title: resolved_title.to_string(),
                        parent_terminal_id: source_tid.map(ToString::to_string),
                        task_text: task_text.map(ToString::to_string),
                        paths: acquired_paths.to_vec(),
                        status: selt_runtime::plan_board::BoardSessionStatus::Working,
                        waiting_on_tasks: Vec::new(),
                        messageable,
                    },
                );
            }
        }
        claims_ok
    }

    fn finalize_handoff_spawn(
        &mut self,
        target_project: &str,
        source_tid: Option<&str>,
        child_tid: &str,
        child_sid: Option<&str>,
        resolved_title: &str,
        handoff_paths: &[String],
    ) {
        let claims_ok = self.register_spawned_child_claims_and_board_entry(
            target_project,
            source_tid,
            child_tid,
            child_sid,
            resolved_title,
            None,
            handoff_paths,
            "handoff paths",
        );
        let announced_paths: &[String] = if claims_ok { handoff_paths } else { &[] };
        if let Some(ptid) = source_tid {
            self.set_external_no_progress_hops(ptid, 0);
            self.notify_existing_handoff_siblings(
                target_project,
                ptid,
                child_tid,
                child_sid,
                resolved_title,
                announced_paths,
            );
        }
    }
}

pub(crate) fn split_provider_model(raw: &str) -> (Option<String>, String) {
    let trimmed = raw.trim();
    if let Some((head, tail)) = trimmed.split_once('/')
        && let Some(pid) = selt_agent::providers::ProviderId::from_id(head.trim())
        && !tail.trim().is_empty()
    {
        return (Some(pid.as_str().to_string()), tail.trim().to_string());
    }
    (None, trimmed.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::RightPane;
    use crate::tests::temp_dir;
    use std::fs;
    use std::sync::mpsc;

    #[test]
    fn cancel_handoff_unblocks_waiters_and_clears_session_handoff() {
        let data_dir = temp_dir("cli-bridge-cancel-handoff");
        let mut state = AppState::with_data_dir(data_dir.clone());
        let proj = state.active_project_key();
        let pid = state
            .previews
            .seed_demo_preview(&proj, "http://localhost:3000", "Demo");
        let (wait_tx, wait_rx) = mpsc::channel();
        state
            .pending_cli_handoffs
            .entry(pid.clone())
            .or_default()
            .push((None, wait_tx));

        let (ack_tx, ack_rx) = mpsc::channel();
        state.handle_cli_command(PendingCliCommand {
            command: json!({
                "type": "cancel_handoff",
                "previewId": pid,
                "reason": "client timed out",
            }),
            reply_tx: ack_tx,
        });
        assert!(ack_rx.recv().unwrap().ok);
        assert!(!state.pending_cli_handoffs.contains_key(&pid));
        let waiter_resp = wait_rx.recv().unwrap();
        assert!(waiter_resp.ok);
        assert_eq!(
            waiter_resp
                .data
                .as_ref()
                .and_then(|d| d["decision"].as_str()),
            Some("cancel")
        );
        assert_eq!(
            waiter_resp.data.as_ref().and_then(|d| d["reason"].as_str()),
            Some("client timed out")
        );
        assert!(
            state
                .previews
                .session_by_id(&pid)
                .unwrap()
                .state
                .handoff
                .is_none()
        );
        let _ = fs::remove_dir_all(&data_dir);
    }

    #[test]
    fn preview_status_with_terminal_id_does_not_hijack_editor_pane() {
        let data_dir = temp_dir("cli-bridge-status-tid");
        let mut state = AppState::with_data_dir(data_dir.clone());
        let proj = state.active_project_key();
        state
            .previews
            .seed_demo_preview(&proj, "http://localhost:3000", "Demo");
        state.set_right_pane(RightPane::Editor);

        let (tx, rx) = mpsc::channel();
        state.handle_cli_command(PendingCliCommand {
            command: json!({
                "type": "preview",
                "action": "status",
                "terminalId": "term-1",
            }),
            reply_tx: tx,
        });
        assert!(rx.recv().unwrap().ok);
        assert_eq!(state.right_pane, RightPane::Editor);
        let _ = fs::remove_dir_all(&data_dir);
    }

    #[test]
    fn cli_bridge_prepares_context_blocks_worldline_and_formats_output() {
        let (cmd, want_json) =
            prepare_cli_command_with_env(json!({ "type": "plan_board_read", "json": true }), |k| {
                match k {
                    "SELT_PROJECT_KEY" => Some("proj-a".into()),
                    "SELT_TERMINAL_ID" => Some("term-7".into()),
                    _ => None,
                }
            })
            .unwrap();
        assert!(want_json);
        assert_eq!(cmd["projectKey"], "proj-a");
        assert_eq!(cmd["terminalId"], "term-7");
        assert_eq!(cmd["sourceTerminalId"], "term-7");
        assert!(cmd.get("json").is_none());

        // Mutating commands rejected inside worldline candidate or when unscoped.
        assert!(
            prepare_cli_command_with_env(
                json!({ "type": "plan_board_post", "message": "hi" }),
                |k| match k {
                    "SELT_PROJECT_KEY" => Some("proj-a".into()),
                    "SELT_WORLDLINE_CANDIDATE" => Some("1".into()),
                    _ => None,
                },
            )
            .is_err()
        );
        assert!(
            prepare_cli_command_with_env(
                json!({ "type": "session_send", "targetTerminalId": "term-2", "message": "hi" }),
                |_| None,
            )
            .is_err()
        );

        // --json must print resp.data even when resp.message is Some(...).
        let resp = CliControlResponse::ok_msg(
            "Plan Board",
            Some(json!({
                "projectKey": "proj-a",
                "paused": false,
                "sessions": [{
                    "terminalId": "term-1",
                    "title": "Claude",
                    "status": "working",
                    "messageable": false,
                    "paths": ["src/main.rs"],
                }],
                "tasks": [{ "id": "t1", "state": "active", "text": "Wire CLI" }],
                "notes": [{
                    "topic": "contract:api",
                    "kind": "contract",
                    "revision": 2,
                    "authorTitle": "Root",
                    "body": "GET /health -> ok",
                }],
            })),
        );
        let json_out = format_cli_response_output("plan_board_read", true, &resp).unwrap();
        assert!(json_out.contains("\"projectKey\": \"proj-a\""));
        assert!(!json_out.eq("Plan Board"));
        let text_out = format_cli_response_output("plan_board_read", false, &resp).unwrap();
        assert!(text_out.contains("Plan Board (proj-a)"));
        assert!(text_out.contains("(board-only)"));
        assert!(text_out.contains("[active] Wire CLI [id:t1]"));
        assert!(text_out.contains("[contract:api] (contract v2, Root): GET /health -> ok"));

        let list_resp = CliControlResponse::ok_msg(
            "Live sessions",
            Some(json!({
                "sessions": [{
                    "terminalId": "term-9",
                    "sessionId": "ext-9",
                    "title": "Claude · Handoff",
                    "kind": "external_cli",
                    "cli": "claude",
                    "busy": true,
                    "exited": false,
                    "messageable": false,
                    "isSelf": true,
                    "parentTerminalId": "term-1",
                }],
            })),
        );
        let list_out = format_cli_response_output("session_list_live", false, &list_resp).unwrap();
        assert!(list_out.contains("external_cli:claude"));
        assert!(list_out.contains("(self)"));
        assert!(list_out.contains("(board-only)"));
        assert!(list_out.contains("parent=term-1"));
    }

    #[test]
    fn external_cli_session_normalization_and_host_hop_guard() {
        use selt_runtime::external_cli::ExternalCli;
        use selt_runtime::external_cli::activity::parse_hook_payload;
        use selt_runtime::external_cli::server::HookMessage;
        use selt_shared::session_inbox::MAX_NO_PROGRESS_HOPS;
        use selt_terminal::state::TerminalTabKind;

        let data_dir = temp_dir("cli-ext-hops");
        let mut state = AppState::with_data_dir(data_dir.clone());
        let events_dir = state.terminals.events_dir().cloned().unwrap();
        fs::create_dir_all(&events_dir).unwrap();
        let proj = state.active_project_key();
        let ext_tid = state.terminals.seed_demo_tab("Claude", b"");
        let agent_tid = state.terminals.seed_demo_tab("Agent", b"");
        if let Some(tab) = state.terminals.tabs.iter_mut().find(|t| t.id == ext_tid) {
            tab.project_key = proj.clone();
            tab.kind = TerminalTabKind::ExternalCli {
                id: "claude".into(),
                label: "Claude".into(),
                program: "claude".into(),
                session_id: Some("ext-sess-1".into()),
            };
        }
        if let Some(tab) = state.terminals.tabs.iter_mut().find(|t| t.id == agent_tid) {
            tab.project_key = proj.clone();
            tab.kind = TerminalTabKind::Agent {
                session_id: Some("agent-sess-1".into()),
                session_file: None,
            };
        }

        // session_list_live accepts sourceTerminalId and includes cli, messageable, isSelf.
        let (tx, rx) = mpsc::channel();
        state.handle_cli_command(PendingCliCommand {
            command: json!({ "type": "session_list_live", "sourceTerminalId": ext_tid }),
            reply_tx: tx,
        });
        let list_data = rx.recv().unwrap().data.unwrap();
        let entries = list_data["sessions"].as_array().unwrap();
        let ext_entry = entries
            .iter()
            .find(|e| e["terminalId"] == ext_tid.as_str())
            .unwrap();
        assert_eq!(ext_entry["cli"], "claude");
        assert_eq!(ext_entry["messageable"], false);
        assert_eq!(ext_entry["isSelf"], true);
        let agent_entry = entries
            .iter()
            .find(|e| e["terminalId"] == agent_tid.as_str())
            .unwrap();
        assert!(agent_entry["cli"].is_null());
        assert_eq!(agent_entry["messageable"], true);
        assert_eq!(agent_entry["isSelf"], false);

        // Unknown sourceTerminalId fails cleanly EVEN when projectKey is also supplied
        // (prevents closed/zombie external CLI processes from mutating board or sending mail).
        let (tx, rx) = mpsc::channel();
        state.handle_cli_command(PendingCliCommand {
            command: json!({
                "type": "session_send",
                "sourceTerminalId": "term-missing",
                "projectKey": proj,
                "targetTerminalId": agent_tid,
                "message": "hello from zombie",
            }),
            reply_tx: tx,
        });
        assert_eq!(
            rx.recv().unwrap().error.as_deref(),
            Some("Source terminal not found")
        );

        let (tx, rx) = mpsc::channel();
        state.handle_cli_command(PendingCliCommand {
            command: json!({
                "type": "plan_board_post",
                "sourceTerminalId": "term-missing",
                "projectKey": proj,
                "topic": "zombie-note",
                "message": "stale post",
            }),
            reply_tx: tx,
        });
        assert_eq!(
            rx.recv().unwrap().error.as_deref(),
            Some("Source terminal not found")
        );

        // Sending to an external CLI with hooks installed but not yet seen succeeds with hooksSeen=false note,
        // then flips to hooksSeen=true once any hook arrives.
        {
            let ext_tab = state
                .terminals
                .tabs
                .iter_mut()
                .find(|t| t.id == ext_tid)
                .unwrap();
            ext_tab.hooks_installed = true;
            ext_tab.hooks_seen = false;
        }
        let (tx, rx) = mpsc::channel();
        state.handle_cli_command(PendingCliCommand {
            command: json!({
                "type": "session_send",
                "sourceTerminalId": agent_tid,
                "targetTerminalId": ext_tid,
                "message": "ping before first hook",
            }),
            reply_tx: tx,
        });
        let pre_hook_resp = rx.recv().unwrap();
        assert!(pre_hook_resp.ok);
        assert_eq!(pre_hook_resp.data.unwrap()["hooksSeen"], false);
        assert!(
            pre_hook_resp
                .message
                .as_deref()
                .is_some_and(|m| m.contains("has not reported any hooks yet"))
        );
        {
            let ext_tab = state
                .terminals
                .tabs
                .iter_mut()
                .find(|t| t.id == ext_tid)
                .unwrap();
            ext_tab.hooks_installed = false;
        }

        // Targeting an external CLI without hooks installed returns the accurate error.
        let (tx, rx) = mpsc::channel();
        state.handle_cli_command(PendingCliCommand {
            command: json!({
                "type": "session_send",
                "sourceTerminalId": agent_tid,
                "targetSessionId": "ext-sess-1",
                "message": "hello ext",
            }),
            reply_tx: tx,
        });
        assert_eq!(
            rx.recv().unwrap().error.as_deref(),
            Some(
                "Target external CLI session does not support inbox delivery (requires hooks installed; coordinate via Plan Board notes)"
            )
        );

        // The prior `agent_tid -> ext_tid` zero-edit send counted hop 1 on the canonical
        // symmetric pair `(agent_tid, ext_tid)`; reset the pair before exercising a full
        // 1..=MAX_NO_PROGRESS_HOPS outbound ramp + overflow check.
        assert_eq!(
            state
                .plan_board_ui
                .peer_hop_tracker
                .effective_hop_for_peer(&agent_tid, &ext_tid),
            1
        );
        state.reset_external_peer_pair_hops(&agent_tid, &ext_tid);

        // Host-side hop guard enforces MAX_NO_PROGRESS_HOPS across varied outbound sends.
        for i in 1..=MAX_NO_PROGRESS_HOPS {
            let (tx, rx) = mpsc::channel();
            state.handle_cli_command(PendingCliCommand {
                command: json!({
                    "type": "session_send",
                    "sourceTerminalId": ext_tid,
                    "targetTerminalId": agent_tid,
                    "message": format!("ping {i}"),
                }),
                reply_tx: tx,
            });
            let resp = rx.recv().unwrap();
            assert!(resp.ok, "send {i} should succeed: {:?}", resp.error);
            assert_eq!(resp.data.unwrap()["hop"], i);
        }
        let (tx, rx) = mpsc::channel();
        state.handle_cli_command(PendingCliCommand {
            command: json!({
                "type": "session_send",
                "sourceTerminalId": ext_tid,
                "targetTerminalId": agent_tid,
                "message": "ping overflow",
            }),
            reply_tx: tx,
        });
        assert!(!rx.recv().unwrap().ok);

        // Reset via successful file-mutating external hook (with tool_use_id overriding tool_target).
        let tab_gen = state
            .terminals
            .tabs
            .iter()
            .find(|t| t.id == ext_tid)
            .unwrap()
            .generation;
        let payload = parse_hook_payload(
            Some(r#"{"hook_event_name":"PostToolUse","tool_name":"Edit","tool_use_id":"u1"}"#),
            None,
            None,
        )
        .unwrap();
        let hook_msg = HookMessage {
            token: String::new(),
            terminal_id: ext_tid.clone(),
            generation: tab_gen,
            cli: Some(ExternalCli::Claude),
            payload: Some(payload.to_string()),
            head: None,
            tail: None,
            delivered_inbox: Vec::new(),
            undelivered_inbox: Vec::new(),
            remaining_on_disk: 0,
            authoritative_on_disk: None,
            observed_at: None,
            stop_continued: false,
            pre_tool_denied_reason: None,
        };
        crate::terminal_chooser::apply_external_hook_message(&mut state, &hook_msg);
        assert!(
            state
                .terminals
                .tabs
                .iter()
                .find(|t| t.id == ext_tid)
                .unwrap()
                .hooks_seen
        );
        assert_eq!(
            state
                .plan_board_ui
                .peer_hop_tracker
                .max_hop_for_terminal(&ext_tid),
            0
        );

        // The Edit-hook reset clears per-target hops AND stamps bilateral edit progress on
        // the next DM (`hop == 0`), after which a follow-up zero-edit DM starts cleanly at hop 1.
        let (tx, rx) = mpsc::channel();
        state.handle_cli_command(PendingCliCommand {
            command: json!({
                "type": "session_send",
                "sourceTerminalId": ext_tid,
                "targetTerminalId": agent_tid,
                "message": "ping after edit reset",
            }),
            reply_tx: tx,
        });
        let resp = rx.recv().unwrap();
        assert!(
            resp.ok,
            "send after edit reset should succeed: {:?}",
            resp.error
        );
        assert_eq!(resp.data.unwrap()["hop"], 0);

        let (tx, rx) = mpsc::channel();
        state.handle_cli_command(PendingCliCommand {
            command: json!({
                "type": "session_send",
                "sourceTerminalId": ext_tid,
                "targetTerminalId": agent_tid,
                "message": "follow-up after edit reset",
            }),
            reply_tx: tx,
        });
        let resp_next = rx.recv().unwrap();
        assert!(
            resp_next.ok,
            "follow-up send after edit reset should succeed: {:?}",
            resp_next.error
        );
        assert_eq!(resp_next.data.unwrap()["hop"], 1);

        // Fill hops again, then reset via human BoardNote.
        state.set_external_no_progress_hops(&ext_tid, MAX_NO_PROGRESS_HOPS);
        state
            .post_plan_board_note_for_project(
                &proj,
                Some("human"),
                "continue",
                None,
                None,
                None,
                None,
                Some("User"),
                0,
                false,
                true,
            )
            .unwrap();
        assert_eq!(
            state
                .plan_board_ui
                .peer_hop_tracker
                .max_hop_for_terminal(&ext_tid),
            0
        );

        // Fill hops again, then reset via user Enter in active tab.
        state.set_external_no_progress_hops(&ext_tid, MAX_NO_PROGRESS_HOPS);
        let ext_idx = state
            .terminals
            .tabs
            .iter()
            .position(|t| t.id == ext_tid)
            .unwrap();
        state.terminals.activate_tab(ext_idx);
        state.reset_external_hops_on_terminal_enter(&rune::KeyEvent {
            key: rune::Key::Enter,
            mods: rune::Mods::default(),
        });
        assert_eq!(
            state
                .plan_board_ui
                .peer_hop_tracker
                .max_hop_for_terminal(&ext_tid),
            0
        );

        let _ = fs::remove_dir_all(&data_dir);
    }

    #[test]
    fn external_cli_preview_enforces_origin_allowlist_and_blocks_secrets() {
        use selt_terminal::state::TerminalTabKind;

        // `prepare_cli_command_with_env` scopes `handoff` from env, rejects worldline candidates,
        // and still allows external OS terminals without SELT_TERMINAL_ID.
        let (ho_env, ho_json) = prepare_cli_command_with_env(
            json!({ "type": "handoff", "target": "agent", "prompt": "work", "focus": false, "json": true }),
            |k| match k {
                "SELT_PROJECT_KEY" => Some("proj-ext".into()),
                "SELT_TERMINAL_ID" => Some("term-4".into()),
                _ => None,
            },
        )
        .unwrap();
        assert!(ho_json);
        assert_eq!(ho_env["projectKey"], "proj-ext");
        assert_eq!(ho_env["terminalId"], "term-4");
        assert!(ho_env.get("json").is_none());

        let (ho_ext, _) = prepare_cli_command_with_env(
            json!({ "type": "handoff", "target": "agent", "prompt": "work", "focus": false }),
            |_| None,
        )
        .unwrap();
        assert!(ho_ext.get("terminalId").is_none());

        assert!(
            prepare_cli_command_with_env(
                json!({ "type": "handoff", "target": "agent", "prompt": "work" }),
                |k| (k == "SELT_WORLDLINE_CANDIDATE").then(|| "1".into()),
            )
            .is_err()
        );

        // `prepare_cli_command_with_env` marks `externalCli: true` when `SELT_EXTERNAL_CLI` is set.
        let (prepared, _) =
            prepare_cli_command_with_env(json!({ "type": "preview", "action": "status" }), |k| {
                match k {
                    "SELT_PROJECT_KEY" => Some("proj-ext".into()),
                    "SELT_TERMINAL_ID" => Some("term-4".into()),
                    "SELT_EXTERNAL_CLI" => Some("gemini".into()),
                    _ => None,
                }
            })
            .unwrap();
        assert_eq!(prepared["externalCli"], true);
        assert_eq!(prepared["projectId"], "proj-ext");
        assert_eq!(prepared["terminalId"], "term-4");

        let data_dir = temp_dir("cli-bridge-ext-preview");
        let mut state = AppState::with_data_dir(data_dir.clone());
        let proj = state.active_project_key();
        let ext_tid = state.terminals.seed_demo_tab("Claude", b"");
        if let Some(tab) = state.terminals.tabs.iter_mut().find(|t| t.id == ext_tid) {
            tab.project_key = proj.clone();
            tab.kind = TerminalTabKind::ExternalCli {
                id: "claude".into(),
                label: "Claude".into(),
                program: "claude".into(),
                session_id: None,
            };
        }

        let send = |state: &mut AppState, command: Value| -> CliControlResponse {
            let (tx, rx) = mpsc::channel();
            state.handle_cli_command(PendingCliCommand {
                command,
                reply_tx: tx,
            });
            rx.recv().unwrap()
        };

        // 1. Localhost tab works automatically via MCP bridge and external CLI tab.
        let local_id =
            state
                .previews
                .seed_demo_preview(&proj, "http://localhost:3000/app", "Local");
        let local_status = send(
            &mut state,
            json!({
                "type": "preview",
                "action": "status",
                "previewId": local_id,
                "mcpBridge": true,
            }),
        );
        assert!(local_status.ok, "localhost status should be allowed");

        // 2. Vaulted `{{secret:...}}` handles are blocked for external CLI callers (both mcpBridge
        //    and terminalId belonging to an ExternalCli tab).
        let secret_mcp = send(
            &mut state,
            json!({
                "type": "preview",
                "action": "fill",
                "selector": "#pw",
                "text": "{{secret:sec_123}}",
                "mcpBridge": true,
            }),
        );
        assert!(!secret_mcp.ok);
        assert!(
            secret_mcp
                .error
                .as_deref()
                .unwrap_or("")
                .contains("{{secret:...}}")
        );
        let secret_tab = send(
            &mut state,
            json!({
                "type": "preview",
                "action": "type",
                "selector": "#pw",
                "text": "{{secret:sec_123}}",
                "terminalId": ext_tid,
            }),
        );
        assert!(!secret_tab.ok);

        let close_local = send(
            &mut state,
            json!({
                "type": "preview",
                "action": "close",
                "previewId": local_id,
                "mcpBridge": true,
            }),
        );
        assert!(close_local.ok);

        // 3. External origins are allowed for external CLI callers without an allowlist rule.
        let ext_pid =
            state
                .previews
                .seed_demo_preview(&proj, "https://example.com/app", "External");
        let ext_status = send(
            &mut state,
            json!({
                "type": "preview",
                "action": "status",
                "previewId": ext_pid,
                "terminalId": ext_tid,
            }),
        );
        assert!(
            ext_status.ok,
            "external origin should succeed for external CLI tab: {:?}",
            ext_status.error
        );
        let ext_status_mcp = send(
            &mut state,
            json!({
                "type": "preview",
                "action": "status",
                "previewId": ext_pid,
                "mcpBridge": true,
            }),
        );
        assert!(
            ext_status_mcp.ok,
            "external origin should succeed via mcpBridge: {:?}",
            ext_status_mcp.error
        );

        let _ = fs::remove_dir_all(&data_dir);
    }

    #[test]
    fn cli_session_read_and_search_resolve_live_terminal_and_format_output() {
        use selt_terminal::state::TerminalTabKind;

        let data_dir = temp_dir("cli-sess-read-search");
        let mut state = AppState::with_data_dir(data_dir.clone());
        let proj = state.active_project_key();

        // Seed a saved Selt agent session transcript under the isolated data_dir.
        let sessions_root = data_dir.join("agent-sessions").join(&proj);
        let bundle_cur = sessions_root.join("sess-parent-1").join("current");
        fs::create_dir_all(&bundle_cur).unwrap();
        fs::write(
            bundle_cur.join("session.jsonl"),
            concat!(
                "{\"type\":\"message\",\"storageSeq\":1,\"message\":{\"role\":\"user\",\"content\":\"Audit symlink loop bug\"}}\n",
                "{\"type\":\"message\",\"storageSeq\":2,\"message\":{\"role\":\"assistant\",\"content\":\"Found circular symlink in cli_install.rs\"}}\n",
            ),
        )
        .unwrap();

        let agent_tid = state.terminals.seed_demo_tab("Selt Agent", b"");
        let ext_tid = state
            .terminals
            .seed_demo_tab("Antigravity", b"VT output line from agy\r\n");
        let shell_tid = state.terminals.seed_demo_tab("Shell", b"");
        if let Some(tab) = state.terminals.tabs.iter_mut().find(|t| t.id == agent_tid) {
            tab.project_key = proj.clone();
            tab.kind = TerminalTabKind::Agent {
                session_id: Some("sess-parent-1".into()),
                session_file: None,
            };
        }
        if let Some(tab) = state.terminals.tabs.iter_mut().find(|t| t.id == ext_tid) {
            tab.project_key = proj.clone();
            tab.kind = TerminalTabKind::ExternalCli {
                id: "gemini".into(),
                label: "Gemini".into(),
                program: "agy".into(),
                session_id: Some("agy-live-1".into()),
            };
        }
        if let Some(tab) = state.terminals.tabs.iter_mut().find(|t| t.id == shell_tid) {
            tab.project_key = proj.clone();
        }

        let send = |state: &mut AppState, cmd: Value| {
            let (tx, rx) = mpsc::channel();
            state.handle_cli_command(PendingCliCommand {
                command: cmd,
                reply_tx: tx,
            });
            rx.recv_timeout(Duration::from_secs(5))
                .expect("cli session response")
        };

        // 1. Read by targetTerminalId resolves live Agent tab -> sess-parent-1.
        let read_by_tid = send(
            &mut state,
            json!({
                "type": "session_read",
                "targetTerminalId": agent_tid,
                "sourceTerminalId": ext_tid,
            }),
        );
        assert!(
            read_by_tid.ok,
            "read by tid failed: {:?}",
            read_by_tid.error
        );
        let read_text = format_cli_response_output("session_read", false, &read_by_tid).unwrap();
        assert!(read_text.contains("Audit symlink loop bug"), "{read_text}");
        assert!(
            read_text.contains("Found circular symlink in cli_install.rs"),
            "{read_text}"
        );

        // 2. Read by targetSessionId works directly too.
        let read_by_sid = send(
            &mut state,
            json!({
                "type": "session_read",
                "targetSessionId": "sess-parent-1",
                "projectKey": proj,
            }),
        );
        assert!(
            read_by_sid.ok,
            "read by sid failed: {:?}",
            read_by_sid.error
        );

        // 3a. Reading an external CLI tab without transcript_path falls back to its VT scrollback.
        let read_ext_vt = send(
            &mut state,
            json!({
                "type": "session_read",
                "targetTerminalId": ext_tid,
                "projectKey": proj,
            }),
        );
        assert!(
            read_ext_vt.ok,
            "ext VT read failed: {:?}",
            read_ext_vt.error
        );
        let vt_data = read_ext_vt.data.as_ref().unwrap();
        assert_eq!(vt_data["source"], "terminal");
        assert!(
            vt_data["text"]
                .as_str()
                .unwrap_or("")
                .contains("VT output line from agy")
        );

        // 3b. Once transcript_path is known, session_read reads structured turns (by tid or sid)
        // and redacts SecretVault values.
        let ext_transcript = data_dir.join("agy-live-1.jsonl");
        fs::write(
            &ext_transcript,
            concat!(
                "{\"type\":\"USER_INPUT\",\"content\":\"<USER_REQUEST>\\nCheck secret handling\\n</USER_REQUEST>\"}\n",
                "{\"type\":\"PLANNER_RESPONSE\",\"model\":\"gemini-4-neon\",\"content\":\"Verified key sk-phase3-secret-9999 safely.\"}\n",
            ),
        )
        .unwrap();
        state
            .secret_vault
            .store("api_key", "test", "sk-phase3-secret-9999", 1)
            .unwrap();
        if let Some(tab) = state.terminals.tabs.iter_mut().find(|t| t.id == ext_tid) {
            tab.transcript_path = Some(ext_transcript);
        }
        let read_ext_sid = send(
            &mut state,
            json!({
                "type": "session_read",
                "targetSessionId": "agy-live-1",
                "projectKey": proj,
            }),
        );
        assert!(
            read_ext_sid.ok,
            "ext sid read failed: {:?}",
            read_ext_sid.error
        );
        let ext_data = read_ext_sid.data.as_ref().unwrap();
        assert_eq!(ext_data["source"], "transcript");
        let ext_text = ext_data["text"].as_str().unwrap_or("");
        assert!(ext_text.contains("Check secret handling"), "{ext_text}");
        assert!(!ext_text.contains("sk-phase3-secret-9999"), "{ext_text}");

        // 3c. Reading a plain Shell tab still fails cleanly.
        let read_shell = send(
            &mut state,
            json!({
                "type": "session_read",
                "targetTerminalId": shell_tid,
                "projectKey": proj,
            }),
        );
        assert!(!read_shell.ok);
        assert!(
            read_shell
                .error
                .as_deref()
                .unwrap_or("")
                .contains("no session transcript")
        );

        // 4. Search finds the saved session and formats readable text output.
        let search_resp = send(
            &mut state,
            json!({
                "type": "session_search",
                "query": "circular symlink",
                "sourceTerminalId": ext_tid,
            }),
        );
        assert!(search_resp.ok, "search failed: {:?}", search_resp.error);
        let search_text =
            format_cli_response_output("session_search", false, &search_resp).unwrap();
        assert!(search_text.contains("sess-parent-1"), "{search_text}");
        assert!(search_text.contains("circular symlink"), "{search_text}");

        let _ = fs::remove_dir_all(&data_dir);
    }

    #[test]
    fn phase1_prepare_cli_command_guards_plan_claims_and_inbox_commands() {
        let ok_env = |k: &str| match k {
            "SELT_PROJECT_KEY" => Some("proj-a".to_string()),
            "SELT_TERMINAL_ID" => Some("term-2".to_string()),
            _ => None,
        };
        let (cmd, want_json) = prepare_cli_command_with_env(
            json!({ "type": "plan_task_dispatch", "target": "muse", "json": true }),
            ok_env,
        )
        .unwrap();
        assert!(want_json);
        assert_eq!(cmd["projectKey"], "proj-a");
        assert_eq!(cmd["sourceTerminalId"], "term-2");

        let wl_env = |k: &str| match k {
            "SELT_PROJECT_KEY" => Some("proj-a".to_string()),
            "SELT_TERMINAL_ID" => Some("term-wl".to_string()),
            "SELT_WORLDLINE_CANDIDATE" => Some("1".to_string()),
            _ => None,
        };
        for ty in [
            "plan_board_delete",
            "plan_task_add",
            "plan_task_dispatch",
            "claims_acquire",
            "inbox_read",
        ] {
            assert!(
                prepare_cli_command_with_env(json!({ "type": ty }), wl_env).is_err(),
                "{ty} must reject Worldline candidate"
            );
        }
    }

    #[test]
    fn phase3_external_post_tool_use_tracks_claims_and_handoff_completed_summary_and_paths() {
        use selt_runtime::external_cli::ExternalCli;
        use selt_runtime::external_cli::server::HookMessage;
        use selt_shared::session_inbox::{SessionInboxKind, peek_session_inbox};
        use selt_terminal::state::{TerminalHandoffParent, TerminalTabKind};

        let data_dir = temp_dir("phase3-ext-obs");
        let events_dir = data_dir.join("events");
        fs::create_dir_all(&events_dir).unwrap();
        let mut state = AppState::with_data_dir(data_dir.clone());
        state.terminals = selt_terminal::state::TerminalManager::new(Some(events_dir.clone()));
        let proj = state.active_project_key();

        let parent_tid = state.terminals.seed_demo_tab("Parent", b"");
        let child_tid = state
            .terminals
            .seed_demo_tab("Claude Child", b"Fallback VT line\r\n");
        if let Some(tab) = state.terminals.tabs.iter_mut().find(|t| t.id == parent_tid) {
            tab.project_key = proj.clone();
            tab.kind = TerminalTabKind::Agent {
                session_id: Some("sess-parent".into()),
                session_file: None,
            };
        }
        let child_gen =
            if let Some(tab) = state.terminals.tabs.iter_mut().find(|t| t.id == child_tid) {
                tab.project_key = proj.clone();
                tab.cwd = data_dir.clone();
                tab.kind = TerminalTabKind::ExternalCli {
                    id: "claude".into(),
                    label: "Claude".into(),
                    program: "claude".into(),
                    session_id: Some("claude-child-1".into()),
                };
                tab.handoff_parent = Some(TerminalHandoffParent {
                    terminal_id: parent_tid.clone(),
                    session_id: Some("sess-parent".into()),
                    notify_on_settle: true,
                });
                tab.generation
            } else {
                panic!("child tab missing");
            };

        let transcript = data_dir.join("claude-child-1.jsonl");
        fs::write(
            &transcript,
            "{\"type\":\"assistant\",\"message\":{\"role\":\"assistant\",\"content\":[{\"type\":\"text\",\"text\":\"Implemented fix in src/observability.rs\"}]}}\n",
        )
        .unwrap();

        let edited_abs = data_dir.join("src/observability.rs");
        let edit_payload = json!({
            "hook_event_name": "PostToolUse",
            "tool_name": "Edit",
            "tool_use_id": "tu-1",
            "tool_input": { "file_path": edited_abs.to_string_lossy() },
            "transcript_path": transcript.to_string_lossy(),
        });
        let mk_msg = |payload: Value| HookMessage {
            token: String::new(),
            terminal_id: child_tid.clone(),
            generation: child_gen,
            cli: Some(ExternalCli::Claude),
            payload: Some(payload.to_string()),
            head: None,
            tail: None,
            delivered_inbox: Vec::new(),
            undelivered_inbox: Vec::new(),
            remaining_on_disk: 0,
            authoritative_on_disk: None,
            observed_at: None,
            stop_continued: false,
            pre_tool_denied_reason: None,
        };

        assert!(crate::terminal_chooser::apply_external_hook_message(
            &mut state,
            &mk_msg(edit_payload),
        ));
        assert!(
            state
                .plan_board_ui
                .project_claims
                .list_for_project(&proj)
                .iter()
                .any(|c| {
                    c.owner_terminal_id == child_tid
                        && c.paths.iter().any(|p| p == "src/observability.rs")
                }),
            "PostToolUse Edit must auto-claim touched file"
        );

        let bash_payload = json!({
            "hook_event_name": "PostToolUse",
            "tool_name": "Bash",
            "tool_use_id": "tu-2",
            "tool_response": { "exit_code": 0 },
        });
        assert!(crate::terminal_chooser::apply_external_hook_message(
            &mut state,
            &mk_msg(bash_payload),
        ));

        let stop_payload = json!({ "hook_event_name": "Stop" });
        assert!(crate::terminal_chooser::apply_external_hook_message(
            &mut state,
            &mk_msg(stop_payload),
        ));

        let inbox = peek_session_inbox(&events_dir, &parent_tid);
        assert_eq!(inbox.len(), 1);
        assert_eq!(inbox[0].kind, SessionInboxKind::HandoffCompleted);
        assert!(
            inbox[0]
                .body
                .contains("Implemented fix in src/observability.rs"),
            "{}",
            inbox[0].body
        );
        assert!(
            inbox[0]
                .touched_paths
                .iter()
                .any(|p| p == "src/observability.rs"),
            "{:?}",
            inbox[0].touched_paths
        );
        assert!(
            inbox[0]
                .body
                .contains("Shell checks observed in child: 1 passed, 0 failed"),
            "{}",
            inbox[0].body
        );

        // Worldline candidate cannot read another session by targetSessionId even without SELT_TERMINAL_ID.
        let (wl_tx, wl_rx) = mpsc::channel();
        state.handle_cli_command(PendingCliCommand {
            command: json!({
                "type": "session_read",
                "targetSessionId": "claude-child-1",
                "projectKey": proj,
                "worldlineCandidate": true,
            }),
            reply_tx: wl_tx,
        });
        let wl_resp = wl_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(!wl_resp.ok);
        assert!(
            wl_resp
                .error
                .as_deref()
                .unwrap_or("")
                .contains("Worldline boundary")
        );

        let _ = fs::remove_dir_all(&data_dir);
    }

    #[test]
    fn cli_tools_subcommand_accepts_text_json_skill_help_and_rejects_invalid_flags() {
        assert_eq!(run_cli_tools_subcommand(&[]), 0);
        assert_eq!(run_cli_tools_subcommand(&["--json".to_string()]), 0);
        assert_eq!(run_cli_tools_subcommand(&["--skill".to_string()]), 0);
        assert_eq!(
            run_cli_tools_subcommand(&["--skill".to_string(), "selt-browser-use".to_string()]),
            0
        );
        assert_eq!(
            run_cli_tools_subcommand(&["--skill=selt-computer-use".to_string()]),
            0
        );
        assert_eq!(run_cli_tools_subcommand(&["--help".to_string()]), 0);
        assert_eq!(run_cli_tools_subcommand(&["--bogus".to_string()]), 2);
        assert_eq!(
            run_cli_tools_subcommand(&["--skill".to_string(), "nonexistent".to_string()]),
            2
        );
        assert_eq!(
            run_cli_tools_subcommand(&["--json".to_string(), "--skill".to_string()]),
            2
        );
    }
}
