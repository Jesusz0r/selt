//! Desktop CLI control server bridge (`v0.1.80:electron/cli-server.ts` + `cli-client.ts`).
//!
//! 1. Thin CLI subcommand client mode (`selt open|verify|preview|attention`) before GUI launch.
//! 2. Desktop `CliControlServer` lifecycle, `SELT_CLI_SOCK`/`SELT_CLI_TOKEN` env export,
//!    and live command dispatch (including blocking Web Preview `handoff`).

use std::path::PathBuf;
use std::time::Duration;

use selt_runtime::cli_server::{
    CliControlResponse, CliControlServer, PendingCliCommand, discover_cli_control,
    parse_cli_subcommand, send_cli_command,
};
use selt_shared::web_preview::{
    HandoffDecision, PreviewAgentRequest, PreviewGetProperty, PreviewLogKind,
    PreviewScrollDirection, ScreenshotFormat, WebPreviewViewport,
};
use serde_json::{Value, json};

use crate::app::{ActivePane, AppState};
use crate::bg_ops::QueuedPreviewRpc;
use crate::notifications::collect_attention_entries;

fn is_blocking_preview_request(req: &PreviewAgentRequest) -> bool {
    !matches!(
        req,
        PreviewAgentRequest::Status { .. }
            | PreviewAgentRequest::Close { .. }
            | PreviewAgentRequest::Logs { .. }
            | PreviewAgentRequest::Handoff { .. }
    )
}

/// If the process was invoked as a `selt` CLI subcommand (`open`, `verify`, `preview`,
/// `attention`), dispatch it to the running Selt desktop instance and return the exit code.
/// Returns `None` when the process should launch the Rune desktop GUI normally.
pub(crate) fn maybe_run_cli_subcommand() -> Option<i32> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let parsed = parse_cli_subcommand(&args)?;
    let command = match parsed {
        Ok(c) => c,
        Err(usage) => {
            eprintln!("{usage}");
            return Some(2);
        }
    };
    let data_dir = crate::app::default_data_dir();
    let Some((sock, token)) = discover_cli_control(Some(&data_dir)) else {
        eprintln!("Selt desktop is not running (no CLI control socket found).");
        return Some(1);
    };
    let mut command = command;
    if command.get("type").and_then(Value::as_str) == Some("preview")
        && let Ok(project_key) = std::env::var("SELT_PROJECT_KEY")
        && !project_key.trim().is_empty()
        && let Some(map) = command.as_object_mut()
    {
        map.entry("projectId".to_string())
            .or_insert_with(|| Value::String(project_key.trim().to_string()));
    }
    let is_long_wait = (command.get("type").and_then(Value::as_str) == Some("preview")
        && command.get("action").and_then(Value::as_str) == Some("handoff"))
        || (command.get("type").and_then(Value::as_str) == Some("verify")
            && command.get("wait").and_then(Value::as_bool) == Some(true));
    let timeout = if is_long_wait {
        Duration::from_secs(300)
    } else {
        Duration::from_secs(25)
    };
    match send_cli_command(&sock, &token, &command, timeout) {
        Ok(resp) => {
            if let Some(msg) = &resp.message {
                println!("{msg}");
            } else if let Some(data) = &resp.data {
                println!(
                    "{}",
                    serde_json::to_string_pretty(data).unwrap_or_else(|_| data.to_string())
                );
            }
            if let Some(err) = &resp.error {
                eprintln!("{err}");
            }
            Some(resp.exit_code)
        }
        Err(err) => {
            eprintln!("{err}");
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
        "screenshot" => PreviewAgentRequest::Screenshot {
            selector,
            rect: None,
            format: Some(ScreenshotFormat::Png),
            preview_id,
        },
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
            preview_id,
        },
        "click" => PreviewAgentRequest::Click {
            selector: selector.ok_or_else(|| "selector is required".to_string())?,
            preview_id,
        },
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
        "press" => PreviewAgentRequest::Press {
            key: cmd
                .get("key")
                .and_then(Value::as_str)
                .ok_or_else(|| "key is required".to_string())?
                .to_string(),
            selector,
            preview_id,
        },
        "wait" => PreviewAgentRequest::Wait {
            ms: cmd.get("ms").and_then(Value::as_u64),
            selector,
            text: cmd
                .get("text")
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
        "hover" => PreviewAgentRequest::Hover {
            selector: selector.ok_or_else(|| "selector is required".to_string())?,
            preview_id,
        },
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
            let token = srv.issue(&next_id, next_gen);
            env.push((
                "SELT_EXTERNAL_HOOK_SOCKET".to_string(),
                srv.socket_path().to_string_lossy().into_owned(),
            ));
            env.push(("SELT_EXTERNAL_HOOK_TOKEN".to_string(), token));
            env.push(("SELT_TERMINAL_GENERATION".to_string(), next_gen.to_string()));
        }
        env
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
            self.status_message = Some(err);
        }
        if let Some(waiters) = self.pending_cli_handoffs.remove(preview_id) {
            let label = match decision {
                HandoffDecision::Continue => "continue",
                HandoffDecision::Cancel => "cancel",
            };
            let open_tabs = self.previews.open_tabs_json_for_project(&proj_id);
            for tx in waiters {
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
                    if let Some(root) = self.active_root()
                        && let Ok(rel) = target.strip_prefix(&root)
                    {
                        self.open_file(&rel.to_string_lossy(), false);
                        if let Some(l) = line {
                            self.editor.goto_line_col(l, col);
                        }
                        if !no_focus {
                            self.active_pane = ActivePane::Editor;
                        }
                        let _ = pending.reply_tx.send(CliControlResponse::ok_msg(
                            format!("Opened {}", rel.display()),
                            None,
                        ));
                    } else if let Some(parent) = target.parent() {
                        let _ = self.open_project_dir(parent);
                        if let Some(name) = target.file_name().and_then(|n| n.to_str()) {
                            self.open_file(name, false);
                            if let Some(l) = line {
                                self.editor.goto_line_col(l, col);
                            }
                            if !no_focus {
                                self.active_pane = ActivePane::Editor;
                            }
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
                let active_project = self.active_project_key();
                let target_project = pending
                    .command
                    .get("projectId")
                    .or_else(|| pending.command.get("project_id"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToString::to_string)
                    .unwrap_or_else(|| active_project.clone());
                let mut req = match json_to_preview_request(&pending.command, &target_project) {
                    Ok(r) => r,
                    Err(e) => {
                        let _ = pending.reply_tx.send(CliControlResponse::err(e));
                        return;
                    }
                };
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
                let is_handoff = matches!(req, PreviewAgentRequest::Handoff { .. });
                let is_close = matches!(req, PreviewAgentRequest::Close { .. });
                let expected_origin = pending
                    .command
                    .get("expectedOrigin")
                    .or_else(|| pending.command.get("expected_origin"))
                    .and_then(Value::as_str)
                    .map(ToString::to_string);
                if let Some(wake) = self.bg_wake.clone()
                    && (self.bg_preview_rpc.is_busy() || is_blocking_preview_request(&req))
                {
                    let redactor = self.secret_vault.redactor();
                    self.bg_preview_rpc.enqueue_or_start(
                        &mut self.previews,
                        QueuedPreviewRpc::Agent {
                            req,
                            target_project,
                            expected_origin,
                            is_handoff,
                            is_close,
                            redactor,
                            reply_tx: pending.reply_tx,
                        },
                        wake,
                    );
                    return;
                }
                let mut resp = self.previews.handle_agent_request_for_project(
                    req,
                    Some(&target_project),
                    expected_origin.as_deref(),
                );
                // Scrub any active vault secrets from preview DOM snapshots, get values, logs, or errors.
                if !self.secret_vault.is_empty() {
                    if let Some(d) = resp.data.as_mut() {
                        self.secret_vault.redact_json(d);
                    }
                    if let Some(e) = resp.error.as_mut() {
                        *e = self.secret_vault.redact_str(e);
                    }
                }
                self.finish_agent_preview_response(
                    &target_project,
                    is_handoff,
                    is_close,
                    resp,
                    pending.reply_tx,
                );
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
                let source_tid = pending
                    .command
                    .get("terminalId")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToString::to_string);
                let explicit_project = pending
                    .command
                    .get("projectKey")
                    .or_else(|| pending.command.get("project_key"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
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

                if matches!(target.as_str(), "agent" | "selt" | "core") {
                    let tab_title = title.clone().or_else(|| {
                        model
                            .as_deref()
                            .map(|m| format!("Agent · {m}"))
                            .or_else(|| Some("Agent · Handoff".to_string()))
                    });
                    match self.spawn_core_agent_handoff(
                        crate::terminal_chooser::CoreAgentHandoffOpts {
                            cwd_override: Some(cwd),
                            project_key_override: Some(target_project.clone()),
                            source_terminal_id: source_tid,
                            provider_override: provider.clone(),
                            model_override: model.clone(),
                            effort_override: effort.clone(),
                            initial_prompt: prompt.to_string(),
                            title_override: tab_title.clone(),
                            focus,
                        },
                    ) {
                        Ok((term_id, session_id)) => {
                            if effective_focus {
                                self.pending_focus_terminal = true;
                            }
                            if is_active_project {
                                let label = tab_title.as_deref().unwrap_or("Agent");
                                self.status_message =
                                    Some(format!("Handed off to {label} · {term_id}"));
                            }
                            let _ = pending.reply_tx.send(CliControlResponse::ok_msg(
                                format!("Opened new Selt agent session ({term_id})"),
                                Some(json!({
                                    "target": "agent",
                                    "terminalId": term_id,
                                    "sessionId": session_id,
                                    "projectKey": target_project,
                                    "provider": provider,
                                    "model": model,
                                    "effort": effort,
                                    "title": tab_title,
                                    "focused": effective_focus,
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
                            cli,
                            prompt,
                            model: model.as_deref(),
                            effort: effort.as_deref(),
                            title_override: title.as_deref(),
                            focus,
                        },
                    ) {
                        Ok(term_id) => {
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
            other => {
                let _ = pending.reply_tx.send(CliControlResponse::err(format!(
                    "Unknown CLI command: {other}"
                )));
            }
        }
    }
}
