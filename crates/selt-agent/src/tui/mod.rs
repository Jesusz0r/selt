//! Native interactive full-screen TUI for `selt-agent` (`v0.1.80:agent-core/tui`).

pub mod auth_flow;
pub mod commands;
pub mod composer;
mod flowchart;
mod highlight;
pub mod interactions;
mod math;
pub mod mcp_ops;
pub mod ops;
mod pickers;
pub mod render;
pub mod selection;
pub mod state;
pub mod subagents_overlay;
mod table;
pub mod term;
pub mod text;
mod workers;

use std::collections::BTreeMap;
use std::io::{self, Write as _};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use selt_shared::permissions::AgentPermissionMode;

use crate::auth::{AuthStore, default_auth_path};
use crate::catalog::{
    format_model_banner, load_authenticated_catalogs, load_provider_models, parse_model_switch,
};
use crate::engine::EngineEvent;
use crate::front_matter::{FrontMatterOpts, build_frozen_system};
use crate::models::{EffortLevel, fallback_context_window};
use crate::permissions::{PermissionDecision, bash_command_prefix, evaluate_bash_permission};
use crate::providers::{ProviderId, provider_definition};
use crate::session::SessionBundle;
use crate::sidecar::SidecarWriter;
use workers::{
    BgSender, BgWorkerMsg, EngineActorHandle, InspectorWorker, LoopEvent, cleanup_on_exit,
    poll_pending_host_images, spawn_bang_bg, spawn_file_index_scan, spawn_mcp_auth_bg,
    spawn_mcp_connect_bg, spawn_oauth_login_bg, spawn_provider_catalog_fetch,
    spawn_rate_catalog_fetch, spawn_session_inbox_watcher, submit_inbox_turn_to_actor,
    submit_or_steer_prompt, submit_turn_to_actor,
};

pub use crate::tui::auth_flow::{
    ParsedAuthCmd, login_picker_items, parse_auth_command, run_logout,
};
pub use crate::tui::commands::{
    SLASH_COMMANDS, SlashCommand, SlashOutcome, apply_choice_selection, apply_list_models,
    apply_model_switch, execute_slash_command, filter_slash_commands, parse_bang_command,
    plan_slash_submit, save_api_key_credential, skill_slash_submit,
};
pub use crate::tui::ops::{
    apply_resume_session, bang_command_context, format_doctor, format_permissions_status,
    load_project_permission_rules, persist_bang_to_session, run_bang_command_blocking,
    run_compact_session, save_project_bash_allow_prefix,
};
pub use crate::tui::render::{ScreenDiffState, render_frame, render_frame_diff};
pub use crate::tui::state::{
    ChoiceItem, ChoiceKind, ChoiceOverlay, SessionMessageDirection, SlashPickerItem,
    TranscriptEntry, TuiAction, TuiApp, TuiSessionConfig,
};
pub use crate::tui::term::{KeyDecoder, RawTerminalGuard, TuiKey, parse_key_bytes, terminal_size};

#[derive(Debug, Clone)]
pub struct InteractiveLaunchOpts {
    pub cwd: PathBuf,
    pub provider_override: Option<ProviderId>,
    pub model_override: Option<String>,
    pub effort: EffortLevel,
    pub permission_mode: AgentPermissionMode,
    pub hide_thinking: bool,
    pub session_bundle_dir: PathBuf,
    pub session_id: String,
    pub initial_session_title: Option<String>,
    pub resume: bool,
    pub sidecar_events_dir: Option<PathBuf>,
    pub terminal_id: Option<String>,
    pub generation: u64,
    pub auth_store_path: Option<PathBuf>,
    pub user_agents_path: Option<PathBuf>,
    pub user_skill_dir: Option<PathBuf>,
}

/// Helper to emit sidecar intervention events for bash approval without leaking raw
/// commands by default (opt-in via `SELT_REMOTE_APPROVAL=1`).
pub fn emit_bash_intervention(sidecar: &SidecarWriter, request_id: &str, command: &str) {
    let summary = if std::env::var("SELT_REMOTE_APPROVAL").as_deref() == Ok("1") {
        format!("Approve bash: {}", command.trim())
    } else if command.starts_with("MCP ") {
        "MCP tool approval requested".to_string()
    } else if command.starts_with("preview ") {
        "Web Preview approval requested".to_string()
    } else if command.starts_with("handoff ") {
        "Session handoff approval requested".to_string()
    } else if command.starts_with("schedule ") {
        "Scheduled task approval requested".to_string()
    } else if command.starts_with("secret ") {
        "Secret action approval requested".to_string()
    } else {
        "Bash command approval requested".to_string()
    };
    sidecar.emit_intervention_requested(request_id, &summary, &["Approve once", "Deny"], false);
}

/// Run the full-screen ANSI TUI event loop on the current POSIX TTY (or return a clean message if non-TTY).
pub fn run_interactive_tui(opts: InteractiveLaunchOpts) -> Result<(), String> {
    let _guard = RawTerminalGuard::enter();
    let auth_path = opts
        .auth_store_path
        .clone()
        .or_else(default_auth_path)
        .ok_or_else(|| "cannot locate ~/.selt/agent/auth.json".to_string())?;
    let auth_store = AuthStore::new(auth_path);
    let env_lookup = |k: &str| std::env::var(k).ok();

    let pinned_provider = opts
        .provider_override
        .filter(|&p| auth_store.resolve_credential(p, env_lookup).is_ok());
    let pin_accepted = pinned_provider.is_some();
    let provider = pinned_provider.or_else(|| auth_store.first_authenticated_provider(env_lookup));
    let model = if opts.provider_override.is_none() || pin_accepted {
        opts.model_override.clone()
    } else {
        None
    }
    .unwrap_or_else(|| {
        provider_definition(provider.unwrap_or(ProviderId::Anthropic))
            .default_models
            .main
            .to_string()
    });
    let context_window = provider
        .map(|p| fallback_context_window(p, &model))
        .unwrap_or(128_000);

    let frozen = build_frozen_system(&FrontMatterOpts {
        cwd: opts.cwd.clone(),
        user_agents_path: opts.user_agents_path.clone(),
        user_skill_dir: opts.user_skill_dir.clone(),
        date_override: None,
        include_probes: false,
        memory_root: crate::prefs::default_memory_root(),
        project_key: crate::prefs::resolve_project_key_for_cwd(&opts.cwd, false),
    });
    let bundle = SessionBundle::new(&opts.session_bundle_dir);

    let mut app = TuiApp::new(TuiSessionConfig {
        provider,
        model,
        cwd: opts.cwd.clone(),
        effort: opts.effort,
        context_window,
        permission_mode: opts.permission_mode,
        plan_mode: false,
        diagnostics: frozen.diagnostics,
        skills: frozen.skills,
    });
    app.thinking_visible = !opts.hide_thinking;

    if opts.resume {
        ops::apply_resume_session(&mut app, &bundle, selt_shared::now_ms());
    } else if app.provider.is_none() {
        app.composer = "/login".to_string();
        app.cursor_chars = app.composer.chars().count();
    }
    ops::load_session_title_into_app(&mut app, &bundle, opts.initial_session_title.as_deref());

    let sidecar = SidecarWriter::new(
        opts.sidecar_events_dir.clone(),
        opts.terminal_id.clone(),
        opts.generation,
    );

    if !_guard.is_tty() {
        return Err(
            "interactive TUI requires a TTY (use -p <prompt> for headless mode)".to_string(),
        );
    }

    let mut stdout = io::stdout();
    let _ = write!(stdout, "\x1b[?1049h\x1b[?2004h\x1b[?7l\x1b[?25l\x1b[4 q");
    let _ = stdout.flush();

    let res = run_tui_loop(&mut app, &auth_store, &bundle, &sidecar, &opts, &mut stdout);

    let _ = write!(
        stdout,
        "\x1b[0 q\x1b[?2026l\x1b[?7h\x1b[?2004l\x1b[?25h\x1b[?1049l"
    );
    let _ = stdout.flush();
    res
}

const RESIZE_FALLBACK_INTERVAL: Duration = Duration::from_secs(5);
const SPINNER_TICK_INTERVAL: Duration = Duration::from_millis(80);
const ESC_FLUSH_TIMEOUT: Duration = Duration::from_millis(25);
const IDLE_POLL_TIMEOUT: Duration = Duration::from_secs(2);

fn run_tui_loop(
    app: &mut TuiApp,
    auth_store: &AuthStore,
    bundle: &SessionBundle,
    sidecar: &SidecarWriter,
    opts: &InteractiveLaunchOpts,
    stdout: &mut io::Stdout,
) -> Result<(), String> {
    // Single unified LoopEvent channel: stdin bytes + background worker messages both wake in 0ms.
    let (loop_tx, loop_rx) = mpsc::channel::<LoopEvent>();
    let key_tx = loop_tx.clone();
    std::thread::spawn(move || {
        forward_stdin_bytes(io::stdin(), key_tx);
    });
    let resize_tx = loop_tx.clone();
    std::thread::spawn(move || {
        while selt_shared::tty::wait_for_sigwinch_blocking() {
            if resize_tx.send(LoopEvent::Resize).is_err() {
                break;
            }
        }
    });
    let term_tx = loop_tx.clone();
    let _ = std::thread::Builder::new()
        .name("selt-tui-term-watch".into())
        .spawn(move || {
            if selt_shared::tty::wait_for_termination_signal_blocking() {
                let _ = term_tx.send(LoopEvent::Terminate);
            }
        });

    let bg_tx = BgSender::new(loop_tx);
    let inbox_stop = Arc::new(AtomicBool::new(false));
    if let (Some(events_dir), Some(tid)) = (&opts.sidecar_events_dir, &opts.terminal_id) {
        spawn_session_inbox_watcher(
            events_dir.clone(),
            tid.clone(),
            bg_tx.clone(),
            Arc::clone(&inbox_stop),
        );
    }
    let mut engine_actor =
        EngineActorHandle::spawn(auth_store.clone(), opts.clone(), bg_tx.clone());
    engine_actor.set_context_window(app.context_window);
    sidecar.emit_session_ready(&opts.session_id, &app.model);
    if let Some(title) = app.session_title.as_deref() {
        sidecar.emit_session_title(title, app.session_title_custom);
    }
    let mut last_emitted_route = (
        app.provider,
        app.model.clone(),
        app.effort,
        app.permission_mode,
    );
    let initial_full = app
        .provider
        .map(|p| format!("{}/{}", p.as_str(), app.model));
    sidecar.emit_agent_settings(
        initial_full.as_deref(),
        Some(app.effort.as_str()),
        None,
        Some(app.permission_mode.as_str()),
    );
    let route_pinned = opts.resume || opts.model_override.is_some();
    let initial_model_for_boot = app.model.clone();
    app.set_file_index_loading();
    spawn_file_index_scan(&opts.cwd, &bg_tx);
    spawn_rate_catalog_fetch(&bg_tx);
    {
        let auth_bg = auth_store.clone();
        let tx_boot = bg_tx.clone();
        let active_prov = app.provider;
        std::thread::spawn(move || {
            let mut seeded = BTreeMap::new();
            // Fetch the active provider's catalog first so live context_window and model hints
            // arrive immediately without waiting on slow or unreachable sibling providers.
            if let Some(prov) = active_prov
                && crate::catalog::provider_has_credential(&auth_bg, prov, &|k| {
                    std::env::var(k).ok()
                })
                && let Ok(models) =
                    crate::catalog::load_provider_models(&auth_bg, prov, |k| std::env::var(k).ok())
            {
                let mut first = BTreeMap::new();
                first.insert(prov, models.clone());
                seeded.insert(prov, models);
                let _ = tx_boot.send(BgWorkerMsg::CatalogLoaded {
                    catalogs: first,
                    errors: Vec::new(),
                    list_query: None,
                    banner_provider: None,
                });
            }
            let (catalogs, _errors) =
                load_authenticated_catalogs(&auth_bg, |k| std::env::var(k).ok(), &seeded, false);
            if !catalogs.is_empty() {
                let _ = tx_boot.send(BgWorkerMsg::CatalogLoaded {
                    catalogs,
                    errors: Vec::new(),
                    list_query: None,
                    banner_provider: None,
                });
            }
        });
    }
    let mut decoder = KeyDecoder::default();
    let mut active_cancel: Option<Arc<AtomicBool>> = None;
    let mut pending_bash_replies: BTreeMap<String, mpsc::Sender<bool>> = BTreeMap::new();
    let mut pending_inbox: Vec<(selt_shared::session_inbox::SessionInboxMessage, bool)> =
        Vec::new();
    let mut pending_mid_turn_notices: Vec<selt_shared::session_inbox::SessionInboxMessage> =
        Vec::new();
    let mut needs_redraw = true;
    let mut last_size = terminal_size();
    let mut last_resize_check = Instant::now();
    let mut last_spin_tick = Instant::now();
    let mut inspector_worker = InspectorWorker::new(bg_tx.clone());
    let mut last_inspector_refresh = Instant::now();
    let mut inspector_list_gen: u64 = 0;
    let mut inspector_detail_gen: u64 = 0;
    let mut inspector_list_inflight: Option<u64> = None;
    let mut inspector_detail_inflight: Option<u64> = None;
    let mut esc_pending_since: Option<Instant> = None;
    let mut clear_screen = false;
    let mut diff_state = ScreenDiffState::default();

    poll_pending_host_images(app, opts);
    let mut startup_submitted = false;
    if let (Some(events_dir), Some(tid)) = (&opts.sidecar_events_dir, &opts.terminal_id) {
        let bridge_id = format!("tui-{}", std::process::id());
        if let Some(ctrl) = crate::host::consume_startup_control(events_dir, tid, &bridge_id) {
            let text = crate::host::structured_startup_text(&ctrl);
            if ctrl.action == "prompt" && !text.trim().is_empty() {
                submit_or_steer_prompt(
                    app,
                    text,
                    bundle,
                    sidecar,
                    &engine_actor,
                    &mut active_cancel,
                );
                startup_submitted = true;
            }
        }
    }
    if !startup_submitted
        && let Ok(initial_prompt) = std::env::var("SELT_INITIAL_PROMPT")
        && !initial_prompt.trim().is_empty()
    {
        submit_or_steer_prompt(
            app,
            initial_prompt,
            bundle,
            sidecar,
            &engine_actor,
            &mut active_cancel,
        );
    }

    loop {
        if selt_shared::tty::termination_signal_received() {
            inbox_stop.store(true, Ordering::Relaxed);
            cleanup_on_exit(&mut active_cancel, &mut pending_bash_replies, sidecar);
            engine_actor.request_shutdown_nonblocking();
            return Ok(());
        }
        let cur_bg = crate::tools::bash::active_background_bash_count();
        if app.active_bg_jobs != cur_bg {
            app.active_bg_jobs = cur_bg;
            needs_redraw = true;
        }
        if needs_redraw {
            let (cols, rows) = last_size;
            if clear_screen {
                let _ = stdout.write_all(b"\x1b[2J");
                diff_state.invalidate();
                clear_screen = false;
            }
            let frame = render_frame_diff(app, cols, rows, &mut diff_state);
            if !frame.is_empty() {
                let _ = stdout.write_all(frame.as_bytes());
                let _ = stdout.flush();
            }
            needs_redraw = false;
        }

        let wait_timeout = if decoder.has_pending_esc() {
            ESC_FLUSH_TIMEOUT
        } else if app.subagent_inspector.is_some() {
            Duration::from_millis(250)
        } else if app.busy {
            SPINNER_TICK_INTERVAL
        } else if app.active_bg_jobs > 0 {
            Duration::from_millis(500)
        } else {
            IDLE_POLL_TIMEOUT
        };

        let mut pending_events = Vec::new();
        match loop_rx.recv_timeout(wait_timeout) {
            Ok(ev) => {
                pending_events.push(ev);
                while let Ok(more) = loop_rx.try_recv() {
                    pending_events.push(more);
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                inbox_stop.store(true, Ordering::Relaxed);
                cleanup_on_exit(&mut active_cancel, &mut pending_bash_replies, sidecar);
                engine_actor.shutdown();
                return Ok(());
            }
        }

        let mut keys = Vec::new();
        let mut saw_key_bytes = false;
        for ev in pending_events {
            match ev {
                LoopEvent::StdinEof => {
                    inbox_stop.store(true, Ordering::Relaxed);
                    cleanup_on_exit(&mut active_cancel, &mut pending_bash_replies, sidecar);
                    engine_actor.shutdown();
                    return Ok(());
                }
                LoopEvent::Terminate => {
                    inbox_stop.store(true, Ordering::Relaxed);
                    cleanup_on_exit(&mut active_cancel, &mut pending_bash_replies, sidecar);
                    engine_actor.request_shutdown_nonblocking();
                    return Ok(());
                }
                LoopEvent::Resize => {
                    let _ = selt_shared::tty::take_sigwinch();
                    last_resize_check = Instant::now();
                    let cur = terminal_size();
                    if cur != last_size {
                        if cur.0 != last_size.0 {
                            app.transcript_selection = None;
                        }
                        last_size = cur;
                        needs_redraw = true;
                        clear_screen = true;
                    }
                }
                LoopEvent::KeyBytes(chunk) => {
                    saw_key_bytes = true;
                    keys.extend(decoder.push_bytes(&chunk));
                }
                LoopEvent::Bg(msg) => {
                    let msg = *msg;
                    needs_redraw = true;
                    match msg {
                        BgWorkerMsg::EngineEvent(ev) => {
                            if matches!(ev, EngineEvent::ToolStart { .. } | EngineEvent::Meter(_))
                                && !pending_mid_turn_notices.is_empty()
                            {
                                for notice in pending_mid_turn_notices.drain(..) {
                                    app.push_incoming_session_message(&notice);
                                }
                                app.scroll_to_bottom();
                            }
                            app.apply_engine_event(&ev);
                        }
                        BgWorkerMsg::InboxMessages(msgs) => {
                            if app.busy && engine_actor.turn_active.load(Ordering::Acquire) {
                                let cloned = msgs.clone();
                                let overflow = engine_actor.mid_turn_inbox.push_batch(msgs);
                                let accepted_len = cloned.len().saturating_sub(overflow.len());
                                pending_mid_turn_notices
                                    .extend(cloned.into_iter().take(accepted_len));
                                for msg in overflow {
                                    pending_inbox.push((msg, false));
                                }
                            } else {
                                for msg in msgs {
                                    pending_inbox.push((msg, false));
                                }
                            }
                        }
                        BgWorkerMsg::FileIndexLoaded(files) => {
                            app.set_file_index(files);
                        }
                        BgWorkerMsg::PromptBashApproval {
                            request_id,
                            command,
                            reason,
                            reply,
                        } => {
                            pending_bash_replies.insert(request_id.clone(), reply);
                            emit_bash_intervention(sidecar, &request_id, &command);
                            let mut items = vec![ChoiceItem {
                                label: "Approve once".into(),
                                value: "approve".into(),
                                description: "Execute this action".into(),
                            }];
                            let prompt = if let Some(mcp_target) = command.strip_prefix("MCP ") {
                                items.push(ChoiceItem {
                                    label: format!("Allow MCP '{mcp_target}' in this project"),
                                    value: format!("allow_mcp:{mcp_target}"),
                                    description: "Save project MCP allow rule and execute".into(),
                                });
                                format!("Approve MCP? ({reason}): {mcp_target}")
                            } else if let Some(rest) = command.strip_prefix("preview ") {
                                let origin = rest.split_whitespace().last().unwrap_or(rest);
                                items.push(ChoiceItem {
                                    label: format!(
                                        "Allow preview origin '{origin}' in this project"
                                    ),
                                    value: format!("allow_preview:{origin}"),
                                    description: "Save project preview origin rule and execute"
                                        .into(),
                                });
                                format!("Approve preview? ({reason}): {rest}")
                            } else if let Some(rest) = command.strip_prefix("handoff ") {
                                format!("Approve handoff? ({reason}): {rest}")
                            } else if let Some(rest) = command.strip_prefix("schedule ") {
                                format!("Approve schedule? ({reason}): {rest}")
                            } else if let Some(rest) = command.strip_prefix("secret ") {
                                format!("Approve blind secret action? ({reason}): {rest}")
                            } else {
                                if let Some(prefix) = bash_command_prefix(&command) {
                                    items.push(ChoiceItem {
                                        label: format!("Allow '{prefix}' in this project"),
                                        value: format!("allow_prefix:{prefix}"),
                                        description: "Save project allow rule and execute".into(),
                                    });
                                }
                                format!("Approve bash? ({reason}): {command}")
                            };
                            items.push(ChoiceItem {
                                label: "Ask on dangerous requests".into(),
                                value: "mode:dangerous".into(),
                                description: "Allow safe commands this terminal".into(),
                            });
                            items.push(ChoiceItem {
                                label: "Always approve".into(),
                                value: "mode:always".into(),
                                description: "Run commands without asking this terminal".into(),
                            });
                            items.push(ChoiceItem {
                                label: "Deny".into(),
                                value: "deny".into(),
                                description: "Refuse execution".into(),
                            });
                            app.open_choice(ChoiceOverlay {
                                kind: ChoiceKind::BashApproval {
                                    request_id,
                                    command: command.clone(),
                                },
                                prompt,
                                items,
                                selected: 0,
                            });
                        }
                        BgWorkerMsg::RatesLoaded(cat) => {
                            engine_actor.set_rate_catalog(cat);
                        }
                        BgWorkerMsg::CompactFinished(res) => {
                            app.busy = false;
                            active_cancel = None;
                            match res {
                                Ok(out) => {
                                    app.estimated_context_tokens = out.estimated_tokens;
                                    let mut note = "(compacted".to_string();
                                    if out.reclaimed > 0 {
                                        note.push_str(&format!("; reclaimed {}", out.reclaimed));
                                    }
                                    if out.summarized {
                                        if let Some(model) = out.summary_model_used.as_deref() {
                                            note.push_str(&format!("; summarized via {model}"));
                                        } else {
                                            note.push_str("; summarized");
                                        }
                                    }
                                    note.push(')');
                                    app.push_system(note, false);
                                }
                                Err(e) => app.push_system(format!("(compact failed: {e})"), true),
                            }
                        }
                        BgWorkerMsg::Finished(res) => {
                            app.busy = false;
                            if !pending_mid_turn_notices.is_empty() {
                                for notice in pending_mid_turn_notices.drain(..) {
                                    app.push_incoming_session_message(&notice);
                                }
                                app.scroll_to_bottom();
                            }
                            let leftovers = engine_actor.mid_turn_inbox.drain_all();
                            if !leftovers.is_empty() {
                                let mut reordered =
                                    Vec::with_capacity(leftovers.len() + pending_inbox.len());
                                for leftover in leftovers {
                                    reordered.push((leftover, true));
                                }
                                reordered.append(&mut pending_inbox);
                                pending_inbox = reordered;
                            }
                            active_cancel = None;
                            app.collapse_streaming_thinking();
                            if app.single_turn_plan {
                                app.plan_mode = false;
                                app.single_turn_plan = false;
                            }
                            match res {
                                Ok(summary) => {
                                    app.tokens_in = summary.total_input_tokens;
                                    app.tokens_out = summary.total_output_tokens;
                                    if let Some(ctx_toks) = summary.last_turn_context_tokens
                                        && ctx_toks > 0
                                    {
                                        app.estimated_context_tokens = ctx_toks;
                                    } else if summary.total_input_tokens > 0 {
                                        app.estimated_context_tokens = summary.total_input_tokens;
                                    }
                                    app.cache_share = summary.cache_share;
                                    if summary.last_call_cost_usd.is_some() {
                                        app.last_call_cost_usd = summary.last_call_cost_usd;
                                    }
                                    app.session_usage = summary.session_usage;
                                    app.delegated_workers = summary.delegated_workers;
                                    if summary.status != "success" {
                                        let crit = summary.critical_class.unwrap_or_default();
                                        app.push_system(
                                            format!("Run settled as {} ({crit})", summary.status),
                                            true,
                                        );
                                    }
                                }
                                Err(e) => app.push_system(format!("Error: {e}"), true),
                            }
                            spawn_file_index_scan(&opts.cwd, &bg_tx);
                            if let Some(next_prompt) = app.dequeue_prompt() {
                                submit_turn_to_actor(
                                    app,
                                    next_prompt,
                                    bundle,
                                    sidecar,
                                    &engine_actor,
                                    &mut active_cancel,
                                );
                            }
                        }
                        BgWorkerMsg::OauthStatus(line) => {
                            app.push_system(line, false);
                        }
                        BgWorkerMsg::OauthFinished { provider, result } => {
                            app.busy = false;
                            active_cancel = None;
                            match result {
                                Ok(summary) => {
                                    engine_actor.invalidate_auth();
                                    app.provider = Some(provider);
                                    app.model = provider_definition(provider)
                                        .default_models
                                        .main
                                        .to_string();
                                    app.context_window =
                                        fallback_context_window(provider, &app.model);
                                    engine_actor.set_context_window(app.context_window);
                                    app.push_system(summary, false);
                                    spawn_provider_catalog_fetch(auth_store, provider, &bg_tx);
                                }
                                Err(e) => app.push_system(format!("Login failed: {e}"), true),
                            }
                        }
                        BgWorkerMsg::BangFinished { cmd, ok, output } => {
                            app.busy = false;
                            active_cancel = None;
                            let _ = ops::persist_bang_to_session(bundle, &cmd, &output);
                            let entry_id = app.alloc_entry_id();
                            app.entries.push(TranscriptEntry::Tool {
                                entry_id,
                                call_id: None,
                                name: "!".to_string(),
                                path: Some(cmd),
                                output,
                                ok,
                                expanded: true,
                            });
                            spawn_file_index_scan(&opts.cwd, &bg_tx);
                        }
                        BgWorkerMsg::McpConnected { reports, notes } => {
                            app.busy = false;
                            app.mcp_reports = reports;
                            engine_actor.refresh_mcp();
                            for note in notes {
                                app.push_system(format!("({note})"), true);
                            }
                            let user_file = mcp_ops::mcp_config_file_for(auth_store);
                            let auth_file = mcp_ops::mcp_auth_file_for(auth_store);
                            if let Ok(entries) = mcp_ops::inspect_effective_mcp_entries(
                                &user_file, &auth_file, &opts.cwd,
                            ) {
                                let status = crate::mcp::command::format_mcp_status(
                                    &entries,
                                    Some(&app.mcp_reports),
                                );
                                app.push_system(status, false);
                            }
                        }
                        BgWorkerMsg::McpAuthStatus(msg) => {
                            app.push_system(msg, false);
                        }
                        BgWorkerMsg::McpAuthFinished { name, result } => {
                            app.busy = false;
                            active_cancel = None;
                            match result {
                                Ok(()) => {
                                    app.push_system(
                                        format!("Authorized MCP '{name}'. Reconnecting..."),
                                        false,
                                    );
                                    spawn_mcp_connect_bg(app, auth_store, &opts.cwd, &bg_tx);
                                }
                                Err(e) => {
                                    app.push_system(
                                        format!("(MCP OAuth failed for '{name}': {e})"),
                                        true,
                                    );
                                }
                            }
                        }
                        BgWorkerMsg::CatalogLoaded {
                            catalogs,
                            errors,
                            list_query,
                            banner_provider,
                        } => {
                            if let Some(query) = list_query {
                                apply_list_models(app, &query, catalogs, errors);
                                if !app.all_catalog_models().is_empty()
                                    && app.composer.is_empty()
                                    && app.choice.is_none()
                                    && app.secret_prompt_for.is_none()
                                {
                                    app.open_model_picker(&query);
                                }
                            } else {
                                for (prov, list) in catalogs {
                                    app.catalogs.insert(prov, list);
                                }
                                if let Some(prov) = banner_provider
                                    && let Some(list) = app.catalogs.get(&prov)
                                    && !list.is_empty()
                                    && app.provider == Some(prov)
                                {
                                    app.push_system(format_model_banner(list, &app.model), false);
                                }
                                if let Some(p) = app.provider {
                                    if !route_pinned
                                        && !app.busy
                                        && app.model == initial_model_for_boot
                                        && let Some(list) = app.catalogs.get(&p)
                                        && let Some(picked) =
                                            crate::catalog::pick_latest_or_preferred_model(
                                                list, &app.model,
                                            )
                                        && picked != app.model
                                    {
                                        app.model = picked;
                                    }
                                    app.context_window =
                                        crate::catalog::catalog_context_or_fallback(
                                            p,
                                            &app.model,
                                            &app.catalogs,
                                        );
                                    engine_actor.set_context_window(app.context_window);
                                }
                            }
                        }
                        BgWorkerMsg::ModelSwitchPrepared { raw_arg, fetched } => {
                            let mut fetched_opt = fetched;
                            apply_model_switch(
                                app,
                                &raw_arg,
                                auth_store,
                                &|k| std::env::var(k).ok(),
                                |prov| match fetched_opt.take() {
                                    Some((p, res)) if p == prov => res,
                                    _ => Err("catalog fetch unavailable".to_string()),
                                },
                            );
                            let _ = ops::persist_route_settings(
                                bundle,
                                app.provider,
                                &app.model,
                                app.effort,
                            );
                            engine_actor.set_context_window(app.context_window);
                        }
                        BgWorkerMsg::SubagentListLoaded { generation, items } => {
                            if inspector_list_inflight == Some(generation) {
                                inspector_list_inflight = None;
                            }
                            if generation == inspector_list_gen
                                && let Some(ref mut insp) = app.subagent_inspector
                            {
                                insp.apply_list(items);
                            }
                        }
                        BgWorkerMsg::SubagentDetailLoaded {
                            generation,
                            target,
                            result,
                        } => {
                            if inspector_detail_inflight == Some(generation) {
                                inspector_detail_inflight = None;
                            }
                            if generation == inspector_detail_gen
                                && let Some(ref mut insp) = app.subagent_inspector
                            {
                                insp.apply_detail(&target, result);
                            }
                        }
                    }
                }
            }
        }

        if decoder.has_pending_esc() {
            let since = *esc_pending_since.get_or_insert_with(Instant::now);
            if !saw_key_bytes && since.elapsed() >= ESC_FLUSH_TIMEOUT {
                keys.extend(decoder.flush_pending_esc());
                esc_pending_since = None;
            }
        } else {
            esc_pending_since = None;
        }

        if app.busy
            && app.subagent_inspector.is_none()
            && last_spin_tick.elapsed() >= SPINNER_TICK_INTERVAL
        {
            app.spin_tick = app.spin_tick.wrapping_add(1);
            last_spin_tick = Instant::now();
            needs_redraw = true;
        }

        if inspector_worker.is_worker_dead() {
            inspector_list_inflight = None;
            inspector_detail_inflight = None;
        }
        if let Some(ref insp) = app.subagent_inspector
            && last_inspector_refresh.elapsed() >= Duration::from_millis(750)
        {
            last_inspector_refresh = Instant::now();
            if inspector_list_inflight.is_none() {
                inspector_list_gen = inspector_list_gen.wrapping_add(1);
                if inspector_worker.request_list(
                    inspector_list_gen,
                    opts.sidecar_events_dir.clone(),
                    opts.terminal_id.clone(),
                ) {
                    inspector_list_inflight = Some(inspector_list_gen);
                }
            }
            if insp.mode == subagents_overlay::InspectorMode::Detail
                && inspector_detail_inflight.is_none()
                && let Some(target) = insp.detail_target.clone()
            {
                inspector_detail_gen = inspector_detail_gen.wrapping_add(1);
                if inspector_worker.request_detail(
                    inspector_detail_gen,
                    opts.sidecar_events_dir.clone(),
                    target,
                ) {
                    inspector_detail_inflight = Some(inspector_detail_gen);
                }
            }
        }

        if selt_shared::tty::take_sigwinch()
            || last_resize_check.elapsed() >= RESIZE_FALLBACK_INTERVAL
        {
            last_resize_check = Instant::now();
            let cur = terminal_size();
            if cur != last_size {
                if cur.0 != last_size.0 {
                    app.transcript_selection = None;
                }
                last_size = cur;
                needs_redraw = true;
                clear_screen = true;
            }
        }

        for k in keys {
            needs_redraw = true;
            match app.handle_key(k) {
                TuiAction::None => {}
                TuiAction::PollPendingImages => {
                    poll_pending_host_images(app, opts);
                    let cur = terminal_size();
                    last_resize_check = Instant::now();
                    if cur != last_size {
                        if cur.0 != last_size.0 {
                            app.transcript_selection = None;
                        }
                        last_size = cur;
                        clear_screen = true;
                    }
                }
                TuiAction::CopyClipboard(text) => {
                    let seq = selection::osc52_copy_sequence(&text);
                    let _ = stdout.write_all(seq.as_bytes());
                    let _ = stdout.flush();
                }
                TuiAction::RefreshSubagentList => {
                    last_inspector_refresh = Instant::now();
                    inspector_list_gen = inspector_list_gen.wrapping_add(1);
                    if inspector_worker.request_list(
                        inspector_list_gen,
                        opts.sidecar_events_dir.clone(),
                        opts.terminal_id.clone(),
                    ) {
                        inspector_list_inflight = Some(inspector_list_gen);
                    } else if let Some(ref mut insp) = app.subagent_inspector {
                        insp.list_loading = false;
                    }
                }
                TuiAction::LoadSubagentDetail(target) => {
                    last_inspector_refresh = Instant::now();
                    inspector_detail_gen = inspector_detail_gen.wrapping_add(1);
                    if inspector_worker.request_detail(
                        inspector_detail_gen,
                        opts.sidecar_events_dir.clone(),
                        target,
                    ) {
                        inspector_detail_inflight = Some(inspector_detail_gen);
                    } else if let Some(ref mut insp) = app.subagent_inspector {
                        insp.detail_loading = false;
                        insp.detail_error =
                            Some("inspector background worker unavailable".to_string());
                    }
                }
                TuiAction::StopInspectable(target) => {
                    // Canonical cancellation order: persist `.cancel` / `.stop` marker FIRST
                    // (never stalled behind slow session_read RPCs), THEN emit sidecar cancel.
                    let _ = subagents_overlay::stop_inspectable_sync(
                        opts.sidecar_events_dir.as_deref(),
                        &target,
                    );
                    if let subagents_overlay::InspectorDetailTarget::Subagent {
                        parent_tid,
                        run_id,
                        ..
                    } = target
                        && opts.terminal_id.as_deref() == Some(parent_tid.as_str())
                    {
                        sidecar.emit_subagent_cancel(&run_id);
                    }
                    last_inspector_refresh = Instant::now();
                    inspector_list_gen = inspector_list_gen.wrapping_add(1);
                    if inspector_worker.request_list(
                        inspector_list_gen,
                        opts.sidecar_events_dir.clone(),
                        opts.terminal_id.clone(),
                    ) {
                        inspector_list_inflight = Some(inspector_list_gen);
                    }
                    if let Some(ref insp) = app.subagent_inspector
                        && insp.mode == subagents_overlay::InspectorMode::Detail
                        && let Some(cur_target) = insp.detail_target.clone()
                    {
                        inspector_detail_gen = inspector_detail_gen.wrapping_add(1);
                        if inspector_worker.request_detail(
                            inspector_detail_gen,
                            opts.sidecar_events_dir.clone(),
                            cur_target,
                        ) {
                            inspector_detail_inflight = Some(inspector_detail_gen);
                        }
                    }
                }
                TuiAction::Exit => {
                    inbox_stop.store(true, Ordering::Relaxed);
                    cleanup_on_exit(&mut active_cancel, &mut pending_bash_replies, sidecar);
                    engine_actor.shutdown();
                    return Ok(());
                }
                TuiAction::Interrupt => {
                    if let Some(c) = &active_cancel {
                        c.store(true, Ordering::Relaxed);
                        app.push_system("Interrupting active turn...", false);
                    }
                }
                TuiAction::SubmitSecret { provider, secret } => {
                    match save_api_key_credential(auth_store, provider, &secret) {
                        Ok(()) => {
                            app.provider = Some(provider);
                            app.model = provider_definition(provider)
                                .default_models
                                .main
                                .to_string();
                            app.context_window = fallback_context_window(provider, &app.model);
                            engine_actor.set_context_window(app.context_window);
                            app.push_system(
                                format!("Saved API key for {}.", provider.as_str()),
                                false,
                            );
                            app.catalogs.remove(&provider);
                            spawn_provider_catalog_fetch(auth_store, provider, &bg_tx);
                        }
                        Err(e) => app.push_system(format!("Login failed: {e}"), true),
                    }
                    app.scroll_to_bottom();
                }
                TuiAction::CancelChoice { kind } => {
                    if let ChoiceKind::BashApproval { request_id, .. } = kind {
                        sidecar.emit_intervention_resolved(&request_id);
                        if let Some(tx) = pending_bash_replies.remove(&request_id) {
                            let _ = tx.send(false);
                        }
                    }
                }
                TuiAction::SelectChoice { kind, value } => {
                    match apply_choice_selection(app, kind, &value) {
                        Some(commands::json_marker::ChoiceEffect::BashApproval {
                            request_id,
                            approved,
                            allow_prefix,
                            ..
                        }) => {
                            if let Some(raw_rule) = allow_prefix {
                                let res = if let Some(mcp) = raw_rule.strip_prefix("mcp:") {
                                    ops::save_project_mcp_allow(&opts.cwd, mcp)
                                } else if let Some(origin) = raw_rule.strip_prefix("preview:") {
                                    ops::save_project_preview_origin(&opts.cwd, origin)
                                } else {
                                    ops::save_project_bash_allow_prefix(&opts.cwd, &raw_rule)
                                };
                                if let Err(err) = res {
                                    app.push_system(format!("({err})"), true);
                                } else {
                                    engine_actor.mark_permission_rules_dirty();
                                }
                            }
                            engine_actor.set_permission_mode(app.permission_mode);
                            if app.permission_mode != last_emitted_route.3 {
                                last_emitted_route.3 = app.permission_mode;
                                let full = app
                                    .provider
                                    .map(|p| format!("{}/{}", p.as_str(), app.model));
                                sidecar.emit_agent_settings(
                                    full.as_deref(),
                                    Some(app.effort.as_str()),
                                    None,
                                    Some(app.permission_mode.as_str()),
                                );
                            }
                            sidecar.emit_intervention_resolved(&request_id);
                            if let Some(tx) = pending_bash_replies.remove(&request_id) {
                                let _ = tx.send(approved);
                            }
                        }
                        Some(commands::json_marker::ChoiceEffect::LogoutProvider(pid)) => {
                            match auth_flow::run_logout(auth_store, pid) {
                                Ok(summary) => {
                                    engine_actor.invalidate_auth();
                                    app.catalogs.remove(&pid);
                                    if app.provider == Some(pid) {
                                        app.provider = None;
                                    }
                                    app.push_system(summary, false);
                                }
                                Err(e) => app.push_system(format!("Logout failed: {e}"), true),
                            }
                        }
                        Some(commands::json_marker::ChoiceEffect::StartOauthLogin {
                            provider,
                            mode,
                        }) => {
                            spawn_oauth_login_bg(
                                app,
                                auth_store,
                                provider,
                                mode,
                                &bg_tx,
                                &mut active_cancel,
                            );
                        }
                        Some(commands::json_marker::ChoiceEffect::BangApproval {
                            command,
                            approved,
                        }) => {
                            if approved {
                                spawn_bang_bg(app, command, &opts.cwd, &bg_tx, &mut active_cancel);
                            } else {
                                app.push_system("(bash denied)", true);
                            }
                        }
                        None => {}
                    }
                }
                TuiAction::RunSlash(line) => {
                    let outcome = execute_slash_command(app, &line, auth_store, bundle, &opts.cwd);
                    if !matches!(outcome, SlashOutcome::CopyClipboard(_) | SlashOutcome::Quit) {
                        app.scroll_to_bottom();
                    }
                    match outcome {
                        SlashOutcome::Handled => {}
                        SlashOutcome::OpenSubagentInspector => {
                            let _ = app.open_subagent_inspector();
                            last_inspector_refresh = Instant::now();
                            inspector_list_gen = inspector_list_gen.wrapping_add(1);
                            if inspector_worker.request_list(
                                inspector_list_gen,
                                opts.sidecar_events_dir.clone(),
                                opts.terminal_id.clone(),
                            ) {
                                inspector_list_inflight = Some(inspector_list_gen);
                            } else if let Some(ref mut insp) = app.subagent_inspector {
                                insp.list_loading = false;
                            }
                        }
                        SlashOutcome::CopyClipboard(text) => {
                            let seq = selection::osc52_copy_sequence(&text);
                            let _ = stdout.write_all(seq.as_bytes());
                            let _ = stdout.flush();
                        }
                        SlashOutcome::SessionTitleChanged { title, custom } => {
                            sidecar.emit_session_title(&title, custom);
                        }
                        SlashOutcome::ClearSession => {
                            crate::tools::bash::reap_background_bash_jobs();
                            crate::tools::preview::clear_session_approved_origins(Some(
                                &opts.session_id,
                            ));
                            engine_actor.reset_engine();
                            if !app.session_title_custom {
                                sidecar.emit_session_title("", false);
                            }
                        }
                        SlashOutcome::Quit => {
                            inbox_stop.store(true, Ordering::Relaxed);
                            cleanup_on_exit(&mut active_cancel, &mut pending_bash_replies, sidecar);
                            engine_actor.shutdown();
                            return Ok(());
                        }
                        SlashOutcome::McpReconnect => {
                            spawn_mcp_connect_bg(app, auth_store, &opts.cwd, &bg_tx);
                        }
                        SlashOutcome::McpAuth { name, url } => {
                            spawn_mcp_auth_bg(
                                app,
                                auth_store,
                                name,
                                url,
                                &bg_tx,
                                &mut active_cancel,
                            );
                        }
                        SlashOutcome::StartOauthLogin { provider, mode } => {
                            spawn_oauth_login_bg(
                                app,
                                auth_store,
                                provider,
                                mode,
                                &bg_tx,
                                &mut active_cancel,
                            );
                        }
                        SlashOutcome::LogoutProvider(_) => {
                            engine_actor.invalidate_auth();
                        }
                        SlashOutcome::ListModels { refresh, query } => {
                            let auth_bg = auth_store.clone();
                            let existing = app.catalogs.clone();
                            let tx_cat = bg_tx.clone();
                            std::thread::spawn(move || {
                                let force = refresh || existing.is_empty();
                                let (catalogs, errors) = load_authenticated_catalogs(
                                    &auth_bg,
                                    |k| std::env::var(k).ok(),
                                    &existing,
                                    force,
                                );
                                let _ = tx_cat.send(BgWorkerMsg::CatalogLoaded {
                                    catalogs,
                                    errors,
                                    list_query: Some(query),
                                    banner_provider: None,
                                });
                            });
                        }
                        SlashOutcome::SwitchModel(raw_arg) => {
                            let env_fn = |k: &str| std::env::var(k).ok();
                            let needs_bg = parse_model_switch(&raw_arg, app.provider).is_some_and(
                                |(next_prov, _)| {
                                    app.provider != Some(next_prov)
                                        && !app.catalogs.contains_key(&next_prov)
                                        && auth_store.resolve_credential(next_prov, env_fn).is_ok()
                                },
                            );
                            if needs_bg {
                                let (next_prov, _) =
                                    parse_model_switch(&raw_arg, app.provider).unwrap();
                                let auth_bg = auth_store.clone();
                                let tx_sw = bg_tx.clone();
                                std::thread::spawn(move || {
                                    let res = load_provider_models(&auth_bg, next_prov, |k| {
                                        std::env::var(k).ok()
                                    });
                                    let _ = tx_sw.send(BgWorkerMsg::ModelSwitchPrepared {
                                        raw_arg,
                                        fetched: Some((next_prov, res)),
                                    });
                                });
                            } else {
                                let existing = app.catalogs.clone();
                                apply_model_switch(app, &raw_arg, auth_store, &env_fn, |prov| {
                                    Ok(existing.get(&prov).cloned().unwrap_or_default())
                                });
                                let _ = ops::persist_route_settings(
                                    bundle,
                                    app.provider,
                                    &app.model,
                                    app.effort,
                                );
                                engine_actor.set_context_window(app.context_window);
                            }
                        }
                        SlashOutcome::ResetPermissions => {
                            let _ = ops::clear_project_permission_rules(&opts.cwd);
                            crate::tools::preview::clear_session_approved_origins(Some(
                                &opts.session_id,
                            ));
                            engine_actor.mark_permission_rules_dirty();
                        }
                        SlashOutcome::ResumeSession => {
                            if app.entries.iter().any(|e| {
                                matches!(
                                    e,
                                    TranscriptEntry::User { .. }
                                        | TranscriptEntry::Assistant { .. }
                                        | TranscriptEntry::SessionMessage { .. }
                                )
                            }) {
                                app.push_system(
                                    "(session already live — /resume only on a fresh engine)",
                                    true,
                                );
                            } else {
                                ops::apply_resume_session(app, bundle, selt_shared::now_ms());
                                if let Some((title, custom)) =
                                    ops::load_session_title_into_app(app, bundle, None)
                                {
                                    sidecar.emit_session_title(&title, custom);
                                }
                            }
                        }
                        SlashOutcome::CompactNow => {
                            if !engine_actor.request_compact(app, &mut active_cancel) {
                                ops::run_compact_session(app, bundle);
                            }
                        }
                        SlashOutcome::StartSkillPrompt(p) => {
                            if app.permission_mode != last_emitted_route.3 {
                                last_emitted_route.3 = app.permission_mode;
                                let full = app
                                    .provider
                                    .map(|pr| format!("{}/{}", pr.as_str(), app.model));
                                sidecar.emit_agent_settings(
                                    full.as_deref(),
                                    Some(app.effort.as_str()),
                                    None,
                                    Some(app.permission_mode.as_str()),
                                );
                            }
                            app.scroll_to_bottom();
                            submit_or_steer_prompt(
                                app,
                                p,
                                bundle,
                                sidecar,
                                &engine_actor,
                                &mut active_cancel,
                            );
                        }
                    }
                }
                TuiAction::RunBang(cmd) => {
                    app.scroll_to_bottom();
                    if app.busy {
                        app.push_system("(engine busy)", true);
                    } else if app.plan_mode {
                        app.push_system("(bash is disabled in read-only /plan mode)", true);
                    } else {
                        let rules = ops::load_project_permission_rules(&opts.cwd);
                        match evaluate_bash_permission(app.permission_mode, &rules, &cmd) {
                            PermissionDecision::Allow => {
                                spawn_bang_bg(app, cmd, &opts.cwd, &bg_tx, &mut active_cancel);
                            }
                            PermissionDecision::Prompt(reason) => {
                                app.open_choice(ChoiceOverlay {
                                    kind: ChoiceKind::BangApproval {
                                        command: cmd.clone(),
                                    },
                                    prompt: format!("Approve bash? ({reason}): {cmd}"),
                                    items: vec![
                                        ChoiceItem {
                                            label: "Approve once".into(),
                                            value: "approve".into(),
                                            description: "Execute command and save output".into(),
                                        },
                                        ChoiceItem {
                                            label: "Deny".into(),
                                            value: "deny".into(),
                                            description: "Refuse execution".into(),
                                        },
                                    ],
                                    selected: 0,
                                });
                            }
                        }
                    }
                }
                TuiAction::SubmitPrompt(prompt) => {
                    if app.permission_mode != last_emitted_route.3 {
                        last_emitted_route.3 = app.permission_mode;
                        let full = app
                            .provider
                            .map(|pr| format!("{}/{}", pr.as_str(), app.model));
                        sidecar.emit_agent_settings(
                            full.as_deref(),
                            Some(app.effort.as_str()),
                            None,
                            Some(app.permission_mode.as_str()),
                        );
                    }
                    app.scroll_to_bottom();
                    submit_or_steer_prompt(
                        app,
                        prompt,
                        bundle,
                        sidecar,
                        &engine_actor,
                        &mut active_cancel,
                    );
                }
            }
        }

        let route_changed = (app.provider, app.model.as_str(), app.effort)
            != (
                last_emitted_route.0,
                last_emitted_route.1.as_str(),
                last_emitted_route.2,
            );
        if route_changed || app.permission_mode != last_emitted_route.3 {
            last_emitted_route = (
                app.provider,
                app.model.clone(),
                app.effort,
                app.permission_mode,
            );
            if route_changed && app.provider.is_some() {
                let _ = ops::ensure_route_settings_persisted(
                    bundle,
                    app.provider,
                    &app.model,
                    app.effort,
                );
            }
            engine_actor.set_permission_mode(app.permission_mode);
            let full = app
                .provider
                .map(|p| format!("{}/{}", p.as_str(), app.model));
            sidecar.emit_agent_settings(
                full.as_deref(),
                Some(app.effort.as_str()),
                None,
                Some(app.permission_mode.as_str()),
            );
        }

        if !pending_mid_turn_notices.is_empty() && !app.busy {
            for notice in pending_mid_turn_notices.drain(..) {
                app.push_incoming_session_message(&notice);
            }
            app.scroll_to_bottom();
            needs_redraw = true;
        }

        if !pending_inbox.is_empty()
            && !app.busy
            && app.choice.is_none()
            && app.secret_prompt_for.is_none()
            && app.provider.is_some()
            && !app.has_queued_prompts()
        {
            let batch = std::mem::take(&mut pending_inbox);
            let _ =
                ops::ensure_route_settings_persisted(bundle, app.provider, &app.model, app.effort);
            submit_inbox_turn_to_actor(app, batch, &engine_actor, &mut active_cancel);
            app.scroll_to_bottom();
            needs_redraw = true;
        }
    }
}

fn forward_stdin_bytes<R: io::Read>(mut reader: R, key_tx: mpsc::Sender<LoopEvent>) {
    let mut buf = [0u8; 1024];
    loop {
        match reader.read(&mut buf) {
            Ok(0) => {
                let _ = key_tx.send(LoopEvent::StdinEof);
                break;
            }
            Ok(n) => {
                if key_tx.send(LoopEvent::KeyBytes(buf[..n].to_vec())).is_err() {
                    break;
                }
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct FlakyStdin {
        step: usize,
    }

    impl io::Read for FlakyStdin {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            self.step += 1;
            match self.step {
                1 | 2 => Err(io::Error::new(io::ErrorKind::Interrupted, "EINTR")),
                3 => {
                    buf[..3].copy_from_slice(b"abc");
                    Ok(3)
                }
                _ => Ok(0),
            }
        }
    }

    #[test]
    fn forward_stdin_bytes_retries_eintr_instead_of_dropping_reader() {
        let (tx, rx) = mpsc::channel();
        forward_stdin_bytes(FlakyStdin { step: 0 }, tx);
        let events: Vec<LoopEvent> = rx.try_iter().collect();
        assert_eq!(events.len(), 2);
        assert!(matches!(&events[0], LoopEvent::KeyBytes(b) if b == b"abc"));
        assert!(matches!(&events[1], LoopEvent::StdinEof));
    }
}
