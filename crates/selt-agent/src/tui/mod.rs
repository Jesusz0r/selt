//! Native interactive full-screen TUI for `selt-agent` (`v0.1.80:agent-core/tui`).

pub mod commands;
pub mod render;
pub mod state;
pub mod term;

use std::collections::BTreeMap;
use std::io::{self, Read as _, Write as _};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::time::Duration;

use selt_shared::permissions::{AgentPermissionMode, ProjectPermissionRules};

use crate::auth::{AuthStore, default_auth_path};
use crate::engine::{AgentConfig, AgentEngine, EngineEvent};
use crate::front_matter::{FrontMatterOpts, build_frozen_system};
use crate::models::{EffortLevel, fallback_context_window};
use crate::protocol::client::UreqProviderClient;
use crate::providers::{
    HeaderOptions, ProviderId, provider_definition, provider_headers, provider_protocol,
};
use crate::session::SessionBundle;
use crate::sidecar::SidecarWriter;

pub use crate::tui::commands::{
    SLASH_COMMANDS, SlashCommand, SlashOutcome, apply_choice_selection, execute_slash_command,
    filter_slash_commands, save_api_key_credential,
};
pub use crate::tui::render::render_frame;
pub use crate::tui::state::{
    ChoiceItem, ChoiceKind, ChoiceOverlay, TranscriptEntry, TuiAction, TuiApp, TuiSessionConfig,
};
pub use crate::tui::term::{KeyDecoder, RawTerminalGuard, TuiKey, parse_key_bytes, terminal_size};

#[derive(Debug, Clone)]
pub struct InteractiveLaunchOpts {
    pub cwd: PathBuf,
    pub provider_override: Option<ProviderId>,
    pub model_override: Option<String>,
    pub effort: EffortLevel,
    pub permission_mode: AgentPermissionMode,
    pub session_bundle_dir: PathBuf,
    pub session_id: String,
    pub resume: bool,
    pub sidecar_events_dir: Option<PathBuf>,
    pub terminal_id: Option<String>,
    pub generation: u64,
    pub auth_store_path: Option<PathBuf>,
    pub user_agents_path: Option<PathBuf>,
    pub user_skill_dir: Option<PathBuf>,
}

/// Helper to create a test/host bash approval gate emitting sidecar intervention events.
pub fn emit_bash_intervention(sidecar: &SidecarWriter, request_id: &str, command: &str) {
    let summary = format!("Approve bash: {}", command.trim());
    sidecar.emit_intervention_requested(request_id, &summary, &["Approve once", "Deny"], false);
}

enum BgWorkerMsg {
    EngineEvent(EngineEvent),
    Finished(Result<(u64, u64, Option<f64>, String, String), String>),
    PromptBashApproval {
        request_id: String,
        command: String,
        reason: String,
        reply: mpsc::Sender<bool>,
    },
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

    let provider = opts
        .provider_override
        .or_else(|| auth_store.first_authenticated_provider(env_lookup));
    let model = opts.model_override.clone().unwrap_or_else(|| {
        provider
            .map(|p| provider_definition(p).default_models.main.to_string())
            .unwrap_or_else(|| "claude-sonnet-5".to_string())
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

    if opts.resume {
        match bundle.replay(None) {
            Ok(replayed) => {
                app.push_system(
                    format!(
                        "Resumed session ({} stored messages).",
                        replayed.messages.len()
                    ),
                    false,
                );
            }
            Err(err) => {
                let stamp = now_ms();
                let _ = bundle.quarantine_bad(stamp);
                app.push_system(
                    format!("Replay failed ({err}); quarantined bad bundle."),
                    true,
                );
            }
        }
    }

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
    let _ = write!(stdout, "\x1b[?1049h\x1b[?2004h\x1b[?25l");
    let _ = stdout.flush();

    let res = run_tui_loop(&mut app, &auth_store, &bundle, &sidecar, &opts, &mut stdout);

    let _ = write!(stdout, "\x1b[?25h\x1b[?2004l\x1b[?1049l");
    let _ = stdout.flush();
    res
}

fn run_tui_loop(
    app: &mut TuiApp,
    auth_store: &AuthStore,
    bundle: &SessionBundle,
    sidecar: &SidecarWriter,
    opts: &InteractiveLaunchOpts,
    stdout: &mut io::Stdout,
) -> Result<(), String> {
    let (key_tx, key_rx) = mpsc::channel::<Vec<u8>>();
    std::thread::spawn(move || {
        let mut stdin = io::stdin();
        let mut buf = [0u8; 1024];
        while let Ok(n) = stdin.read(&mut buf) {
            if n == 0 {
                break;
            }
            if key_tx.send(buf[..n].to_vec()).is_err() {
                break;
            }
        }
    });

    let (bg_tx, bg_rx) = mpsc::channel::<BgWorkerMsg>();
    let mut decoder = KeyDecoder::default();
    let mut active_cancel: Option<Arc<AtomicBool>> = None;
    let mut pending_bash_replies: BTreeMap<String, mpsc::Sender<bool>> = BTreeMap::new();
    let mut needs_redraw = true;
    let mut worker_handle: Option<std::thread::JoinHandle<()>> = None;
    let mut last_size = terminal_size();
    let mut resize_ticks: u8 = 0;
    let mut first_size_check = true;
    let mut clear_screen = false;

    loop {
        if needs_redraw {
            let (cols, rows) = last_size;
            if clear_screen {
                let _ = stdout.write_all(b"\x1b[2J");
                clear_screen = false;
            }
            let frame = render_frame(app, cols, rows);
            let _ = stdout.write_all(frame.as_bytes());
            let _ = stdout.flush();
            needs_redraw = false;
        }

        while let Ok(msg) = bg_rx.try_recv() {
            needs_redraw = true;
            match msg {
                BgWorkerMsg::EngineEvent(ev) => app.apply_engine_event(&ev),
                BgWorkerMsg::PromptBashApproval {
                    request_id,
                    command,
                    reason,
                    reply,
                } => {
                    pending_bash_replies.insert(request_id.clone(), reply);
                    emit_bash_intervention(sidecar, &request_id, &command);
                    app.choice = Some(ChoiceOverlay {
                        kind: ChoiceKind::BashApproval {
                            request_id,
                            command: command.clone(),
                        },
                        prompt: format!("Approve bash? ({reason}): {command}"),
                        items: vec![
                            ChoiceItem {
                                label: "Approve once".into(),
                                value: "approve".into(),
                                description: "Execute this command".into(),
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
                BgWorkerMsg::Finished(res) => {
                    app.busy = false;
                    active_cancel = None;
                    app.collapse_streaming_thinking();
                    if let Some(h) = worker_handle.take() {
                        let _ = h.join();
                    }
                    match res {
                        Ok((tin, tout, cache, status, crit)) => {
                            app.tokens_in = app.tokens_in.saturating_add(tin);
                            app.tokens_out = app.tokens_out.saturating_add(tout);
                            app.cache_share = cache;
                            if status != "success" {
                                app.push_system(format!("Run settled as {status} ({crit})"), true);
                            }
                        }
                        Err(e) => app.push_system(format!("Error: {e}"), true),
                    }
                }
            }
        }

        let mut keys = Vec::new();
        if let Ok(chunk) = key_rx.recv_timeout(Duration::from_millis(60)) {
            keys.extend(decoder.push_bytes(&chunk));
            while let Ok(more) = key_rx.try_recv() {
                keys.extend(decoder.push_bytes(&more));
            }
            let cur = terminal_size();
            if cur != last_size {
                last_size = cur;
                needs_redraw = true;
                clear_screen = true;
            }
        } else {
            keys.extend(decoder.flush_pending_esc());
            if app.busy {
                app.spin_tick = app.spin_tick.wrapping_add(1);
                needs_redraw = true;
            }
            resize_ticks = resize_ticks.wrapping_add(1);
            if first_size_check || resize_ticks >= 3 {
                first_size_check = false;
                resize_ticks = 0;
                let cur = terminal_size();
                if cur != last_size {
                    last_size = cur;
                    needs_redraw = true;
                    clear_screen = true;
                }
            }
        }

        for k in keys {
            needs_redraw = true;
            match app.handle_key(k) {
                TuiAction::None => {}
                TuiAction::Exit => {
                    if let Some(c) = active_cancel.take() {
                        c.store(true, Ordering::Relaxed);
                    }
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
                            app.push_system(
                                format!("Saved API key for {}.", provider.as_str()),
                                false,
                            );
                        }
                        Err(e) => app.push_system(format!("Login failed: {e}"), true),
                    }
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
                    if let Some(commands::json_marker::ChoiceEffect::BashApproval {
                        request_id,
                        approved,
                    }) = apply_choice_selection(app, kind, &value)
                    {
                        sidecar.emit_intervention_resolved(&request_id);
                        if let Some(tx) = pending_bash_replies.remove(&request_id) {
                            let _ = tx.send(approved);
                        }
                    }
                }
                TuiAction::RunSlash(line) => {
                    match execute_slash_command(app, &line, auth_store, bundle, &opts.cwd) {
                        SlashOutcome::Handled => {}
                        SlashOutcome::Quit => return Ok(()),
                        SlashOutcome::ClearSession => {}
                        SlashOutcome::CompactNow => {
                            app.push_system(
                                "Context compaction applies at next turn boundary.",
                                false,
                            );
                        }
                        SlashOutcome::StartSkillPrompt(p) => {
                            if !app.busy {
                                spawn_turn_worker(
                                    app,
                                    p,
                                    auth_store,
                                    opts,
                                    &bg_tx,
                                    &mut active_cancel,
                                    &mut worker_handle,
                                );
                            }
                        }
                    }
                }
                TuiAction::SubmitPrompt(prompt) => {
                    if app.busy {
                        app.push_system("Agent is working; press Ctrl+C to interrupt.", true);
                    } else {
                        spawn_turn_worker(
                            app,
                            prompt,
                            auth_store,
                            opts,
                            &bg_tx,
                            &mut active_cancel,
                            &mut worker_handle,
                        );
                    }
                }
            }
        }
    }
}

fn spawn_turn_worker(
    app: &mut TuiApp,
    prompt: String,
    auth_store: &AuthStore,
    opts: &InteractiveLaunchOpts,
    bg_tx: &mpsc::Sender<BgWorkerMsg>,
    active_cancel: &mut Option<Arc<AtomicBool>>,
    worker_handle: &mut Option<std::thread::JoinHandle<()>>,
) {
    let Some(provider) = app.provider else {
        app.push_system("No active provider. Run /login first.", true);
        return;
    };
    let env_lookup = |k: &str| std::env::var(k).ok();
    let auth = match auth_store.resolve_credential(provider, env_lookup) {
        Ok(a) => a,
        Err(e) => {
            app.push_system(format!("Credential error: {e}"), true);
            return;
        }
    };

    app.push_user(&prompt);
    app.busy = true;
    let cancel = Arc::new(AtomicBool::new(false));
    *active_cancel = Some(Arc::clone(&cancel));

    let model = app.model.clone();
    let effort = app.effort;
    let perm_mode = app.permission_mode;
    let plan_mode = app.plan_mode;
    let cwd = app.cwd.clone();
    let session_id = opts.session_id.clone();
    let bundle_dir = opts.session_bundle_dir.clone();
    let sidecar_dir = opts.sidecar_events_dir.clone();
    let terminal_id = opts.terminal_id.clone();
    let generation = opts.generation;
    let user_agents_path = opts.user_agents_path.clone();
    let user_skill_dir = opts.user_skill_dir.clone();
    let tx = bg_tx.clone();

    let req_seq = std::sync::atomic::AtomicU64::new(1);
    let tx_hook = bg_tx.clone();
    let approve_bash = Arc::new(move |command: &str, reason: &str| {
        let req_id = format!("req-{}", req_seq.fetch_add(1, Ordering::Relaxed));
        let (r_tx, r_rx) = mpsc::channel();
        if tx_hook
            .send(BgWorkerMsg::PromptBashApproval {
                request_id: req_id,
                command: command.to_string(),
                reason: reason.to_string(),
                reply: r_tx,
            })
            .is_err()
        {
            return false;
        }
        r_rx.recv().unwrap_or(false)
    });

    *worker_handle = Some(std::thread::spawn(move || {
        let proto = provider_protocol(provider, &model, None);
        let headers = provider_headers(
            provider,
            &auth.token,
            &HeaderOptions {
                env_name: auth.env_name,
                account_id: None,
                session_id: Some(session_id.clone()),
                protocol: Some(proto),
            },
        );
        let mut engine = AgentEngine::new(
            AgentConfig {
                provider,
                model,
                cwd,
                user_agents_path,
                user_skill_dir,
                session_id,
                session_bundle: SessionBundle::new(bundle_dir),
                sidecar: SidecarWriter::new(sidecar_dir, terminal_id, generation),
                effort,
                max_tokens: 8192,
                context_window: None,
                permission_mode: perm_mode,
                permission_rules: ProjectPermissionRules::default(),
                plan_mode,
                read_only: false,
                worldline_candidate: false,
                approve_bash: Some(approve_bash),
                cancel,
            },
            UreqProviderClient::new(provider, auth.base_url, headers),
        );
        let _ = engine.replay_existing();
        let res = engine
            .run_prompt(&prompt, None, &mut |ev| {
                let _ = tx.send(BgWorkerMsg::EngineEvent(ev));
            })
            .map(|s| {
                (
                    s.total_input_tokens,
                    s.total_output_tokens,
                    s.cache_share,
                    s.status,
                    s.critical_class.unwrap_or_default(),
                )
            });
        let _ = tx.send(BgWorkerMsg::Finished(res));
    }));
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}
