//! Persistent `AgentEngine` actor + background workers for `selt-agent` TUI.
//!
//! Keeps one live `AgentEngine<UreqProviderClient>` across turns so prompt steering,
//! `subagent_registry`, MCP connections, `RequestOverlays`, `PruneCooldown`,
//! `CacheUsageTracker`, and `codex_turn_state` persist cleanly between prompts.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, mpsc};
use std::time::Duration;

use selt_shared::permissions::{AgentPermissionMode, ProjectPermissionRules};
use selt_shared::session_inbox::{
    SessionInboxKind, SessionInboxMessage, apply_inbox_batch_hop, drain_session_inbox,
    format_inbox_messages_for_prompt, has_unread_session_inbox, sweep_stale_session_inbox_claims,
};
use serde_json::Value;

use crate::auth::{AuthStore, CredentialSource};
use crate::cache_policy::{CacheCapabilityGate, CacheRole, cache_identity_for, cache_session_seed};
use crate::catalog::{CatalogRouteHints, ModelInfo, find_catalog_model, load_provider_models};
use crate::engine::{
    AgentConfig, AgentEngine, EngineEvent, MidTurnInboxQueue, RunSummary, SteeringQueue,
    SubagentRuntimeConfig,
};
use crate::engine_runtime::{CompactOutcome, TurnConfigUpdate};
use crate::mcp::client::{McpServerReport, McpSession};
use crate::mcp::config::{allow_loopback_mcp, load_mcp_configs};
use crate::mcp::oauth::authenticate_mcp_server;
use crate::models::EffortLevel;
use crate::protocol::client::UreqProviderClient;
use crate::providers::{HeaderOptions, LoginMode, ProviderId, ProviderProtocol, provider_headers};
use crate::rates::{
    RateCatalog, default_rate_catalog_cache_path, fetch_models_dev_catalog,
    load_cached_rate_catalog, save_cached_rate_catalog,
};
use crate::session::SessionBundle;
use crate::sidecar::SidecarWriter;
use crate::tui::InteractiveLaunchOpts;
use crate::tui::auth_flow;
use crate::tui::mcp_ops;
use crate::tui::ops;
use crate::tui::state::TuiApp;
use crate::tui::subagents_overlay::{
    InspectableAgent, InspectorDetailData, InspectorDetailTarget, load_inspector_detail_sync,
    load_inspector_list_sync,
};

pub(super) enum LoopEvent {
    KeyBytes(Vec<u8>),
    StdinEof,
    #[allow(dead_code)]
    Resize,
    Terminate,
    Bg(Box<BgWorkerMsg>),
}

#[derive(Clone)]
pub(super) struct BgSender(mpsc::Sender<LoopEvent>);

impl BgSender {
    pub(super) fn new(tx: mpsc::Sender<LoopEvent>) -> Self {
        Self(tx)
    }

    pub(super) fn send(&self, msg: BgWorkerMsg) -> Result<(), Box<mpsc::SendError<LoopEvent>>> {
        self.0.send(LoopEvent::Bg(Box::new(msg))).map_err(Box::new)
    }
}

pub(super) enum BgWorkerMsg {
    EngineEvent(EngineEvent),
    Finished(Result<RunSummary, String>),
    CompactFinished(Result<CompactOutcome, String>),
    RatesLoaded(Arc<RateCatalog>),
    FileIndexLoaded(Vec<String>),
    PromptBashApproval {
        request_id: String,
        command: String,
        reason: String,
        reply: mpsc::Sender<bool>,
    },
    CatalogLoaded {
        catalogs: BTreeMap<ProviderId, Vec<ModelInfo>>,
        errors: Vec<String>,
        list_query: Option<String>,
        banner_provider: Option<ProviderId>,
    },
    ModelSwitchPrepared {
        raw_arg: String,
        fetched: Option<(ProviderId, Result<Vec<ModelInfo>, String>)>,
    },
    OauthStatus(String),
    OauthFinished {
        provider: ProviderId,
        result: Result<String, String>,
    },
    BangFinished {
        cmd: String,
        ok: bool,
        output: String,
    },
    McpConnected {
        reports: Vec<McpServerReport>,
        notes: Vec<String>,
    },
    McpAuthStatus(String),
    McpAuthFinished {
        name: String,
        result: Result<(), String>,
    },
    InboxMessages(Vec<SessionInboxMessage>),
    SubagentListLoaded {
        generation: u64,
        items: Vec<InspectableAgent>,
    },
    SubagentDetailLoaded {
        generation: u64,
        target: InspectorDetailTarget,
        result: Result<InspectorDetailData, String>,
    },
}

struct RunPromptJob {
    prompt: String,
    images: Vec<Value>,
    completed_subagents: Vec<SessionInboxMessage>,
    inbox_hop_messages: Vec<SessionInboxMessage>,
    no_progress_hops: u8,
    provider: ProviderId,
    model: String,
    effort: EffortLevel,
    context_window: u64,
    output_limit: Option<u64>,
    catalog_hints: CatalogRouteHints,
    permission_mode: AgentPermissionMode,
    permission_rules: ProjectPermissionRules,
    plan_mode: bool,
    cancel: Arc<AtomicBool>,
}

struct CompactJob {
    provider: ProviderId,
    model: String,
    effort: EffortLevel,
    context_window: u64,
    output_limit: Option<u64>,
    catalog_hints: CatalogRouteHints,
    permission_mode: AgentPermissionMode,
    permission_rules: ProjectPermissionRules,
    plan_mode: bool,
    cancel: Arc<AtomicBool>,
}

enum EngineCmd {
    RunPrompt(Box<RunPromptJob>),
    CompactNow(Box<CompactJob>),
    SetRateCatalog(Arc<RateCatalog>),
    RefreshMcp,
    InvalidateAuth,
    ResetEngine,
    Shutdown,
}

#[derive(Clone)]
struct LivePermissionSync {
    mode: Arc<std::sync::atomic::AtomicU8>,
    rules_dirty: Arc<AtomicBool>,
}

impl LivePermissionSync {
    fn new(mode: AgentPermissionMode) -> Self {
        Self {
            mode: Arc::new(std::sync::atomic::AtomicU8::new(
                crate::engine::encode_permission_mode(mode),
            )),
            rules_dirty: Arc::new(AtomicBool::new(false)),
        }
    }
}

pub(super) struct EngineActorHandle {
    cmd_tx: mpsc::Sender<EngineCmd>,
    pub(super) steering: SteeringQueue,
    pub(super) mid_turn_inbox: MidTurnInboxQueue,
    pub(super) turn_active: Arc<AtomicBool>,
    live_permissions: LivePermissionSync,
    live_context_window: Arc<AtomicU64>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl EngineActorHandle {
    pub(super) fn spawn(
        auth_store: AuthStore,
        opts: InteractiveLaunchOpts,
        bg_tx: BgSender,
    ) -> Self {
        let (cmd_tx, cmd_rx) = mpsc::channel::<EngineCmd>();
        let steering = SteeringQueue::default();
        let steering_bg = steering.clone();
        let mid_turn_inbox = MidTurnInboxQueue::default();
        let mid_turn_inbox_bg = mid_turn_inbox.clone();
        let turn_active = Arc::new(AtomicBool::new(false));
        let turn_active_bg = Arc::clone(&turn_active);
        let live_permissions = LivePermissionSync::new(opts.permission_mode);
        let live_permissions_bg = live_permissions.clone();
        let live_context_window = Arc::new(AtomicU64::new(0));
        let live_context_window_bg = Arc::clone(&live_context_window);

        let handle = std::thread::spawn(move || {
            run_engine_actor(
                cmd_rx,
                auth_store,
                opts,
                bg_tx,
                steering_bg,
                mid_turn_inbox_bg,
                turn_active_bg,
                live_permissions_bg,
                live_context_window_bg,
            );
        });
        Self {
            cmd_tx,
            steering,
            mid_turn_inbox,
            turn_active,
            live_permissions,
            live_context_window,
            handle: Some(handle),
        }
    }

    pub(super) fn set_permission_mode(&self, mode: AgentPermissionMode) {
        self.live_permissions.mode.store(
            crate::engine::encode_permission_mode(mode),
            Ordering::Release,
        );
    }

    pub(super) fn set_context_window(&self, context_window: u64) {
        self.live_context_window
            .store(context_window, Ordering::Release);
    }

    pub(super) fn mark_permission_rules_dirty(&self) {
        self.live_permissions
            .rules_dirty
            .store(true, Ordering::Release);
    }

    pub(super) fn set_rate_catalog(&self, catalog: Arc<RateCatalog>) {
        let _ = self.cmd_tx.send(EngineCmd::SetRateCatalog(catalog));
    }

    pub(super) fn refresh_mcp(&self) {
        let _ = self.cmd_tx.send(EngineCmd::RefreshMcp);
    }

    pub(super) fn invalidate_auth(&self) {
        let _ = self.cmd_tx.send(EngineCmd::InvalidateAuth);
    }

    pub(super) fn reset_engine(&self) {
        let _ = self.cmd_tx.send(EngineCmd::ResetEngine);
    }

    pub(super) fn request_compact(
        &self,
        app: &mut TuiApp,
        active_cancel: &mut Option<Arc<AtomicBool>>,
    ) -> bool {
        let Some(provider) = app.provider else {
            return false;
        };
        let cancel = Arc::new(AtomicBool::new(false));
        *active_cancel = Some(Arc::clone(&cancel));
        app.busy = true;
        let matched_model = app
            .catalogs
            .get(&provider)
            .and_then(|list| find_catalog_model(list, &app.model));
        let output_limit = matched_model.and_then(|m| m.output_limit);
        let catalog_hints = matched_model
            .map(CatalogRouteHints::from_model)
            .unwrap_or_default();
        let permission_rules = ops::load_project_permission_rules(&app.cwd);
        self.set_permission_mode(app.permission_mode);
        self.set_context_window(app.context_window);
        let _ = self.cmd_tx.send(EngineCmd::CompactNow(Box::new(CompactJob {
            provider,
            model: app.model.clone(),
            effort: app.effort,
            context_window: app.context_window,
            output_limit,
            catalog_hints,
            permission_mode: app.permission_mode,
            permission_rules,
            plan_mode: app.plan_mode,
            cancel,
        })));
        true
    }

    pub(super) fn shutdown(&mut self) {
        let _ = self.cmd_tx.send(EngineCmd::Shutdown);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }

    /// Signal the engine actor to shut down without blocking the TUI exit path on
    /// an in-flight network request (used on `SIGTERM`/`SIGHUP` so ANSI/termios
    /// teardown runs immediately).
    pub(super) fn request_shutdown_nonblocking(&mut self) {
        let _ = self.cmd_tx.send(EngineCmd::Shutdown);
        let _ = self.handle.take();
    }
}

#[derive(Clone, PartialEq, Eq)]
struct RouteKey {
    provider: ProviderId,
    base_url: String,
    protocol: ProviderProtocol,
    source: CredentialSource,
    account_id: Option<String>,
    static_token: Option<String>,
}

impl RouteKey {
    fn from_resolved(
        provider: ProviderId,
        protocol: ProviderProtocol,
        auth: &crate::auth::ResolvedAuth,
    ) -> Self {
        Self {
            provider,
            base_url: auth.base_url.clone(),
            protocol,
            source: auth.source,
            account_id: auth.account_id.clone(),
            static_token: (auth.source != CredentialSource::Oauth).then(|| auth.token.clone()),
        }
    }
}

fn route_matches_active(
    active_route: Option<&RouteKey>,
    auth_store: &AuthStore,
    provider: ProviderId,
    protocol: ProviderProtocol,
) -> bool {
    let Some(active) = active_route else {
        return false;
    };
    auth_store
        .resolve_credential(provider, |k| std::env::var(k).ok())
        .ok()
        .is_some_and(|cred| *active == RouteKey::from_resolved(provider, protocol, &cred))
}

struct EngineBuildParams {
    provider: ProviderId,
    model: String,
    effort: EffortLevel,
    context_window: u64,
    output_limit: Option<u64>,
    catalog_hints: CatalogRouteHints,
    permission_mode: AgentPermissionMode,
    live_permissions: LivePermissionSync,
    live_context_window: Arc<AtomicU64>,
    permission_rules: ProjectPermissionRules,
    plan_mode: bool,
    cancel: Arc<AtomicBool>,
}

#[allow(clippy::too_many_arguments)]
fn build_engine_for_route(
    auth_store: &AuthStore,
    opts: &InteractiveLaunchOpts,
    bg_tx: &BgSender,
    steering: &SteeringQueue,
    mid_turn_inbox: &MidTurnInboxQueue,
    rate_catalog: Option<&Arc<RateCatalog>>,
    cache_gate: &Arc<CacheCapabilityGate>,
    p: EngineBuildParams,
) -> Result<(AgentEngine<UreqProviderClient>, RouteKey), String> {
    let EngineBuildParams {
        provider,
        model,
        effort,
        context_window,
        output_limit,
        catalog_hints,
        permission_mode,
        live_permissions,
        live_context_window,
        permission_rules,
        plan_mode,
        cancel,
    } = p;
    let auth = auth_store.resolve_credential(provider, |k| std::env::var(k).ok())?;
    let proto = catalog_hints.resolve_protocol(provider, &model);
    let cache_key = cache_identity_for(
        &cache_session_seed(Some(&opts.session_id)),
        CacheRole::Main,
        provider,
        proto,
        &auth.base_url,
    )
    .map(|id| id.key);
    let headers = provider_headers(
        provider,
        &auth.token,
        &HeaderOptions {
            env_name: auth.env_name.clone(),
            account_id: auth.account_id.clone(),
            session_id: cache_key.clone(),
            protocol: Some(proto),
            codex_turn_state: None,
        },
    );
    let route_key = RouteKey::from_resolved(provider, proto, &auth);
    let client = UreqProviderClient::new(provider, auth.base_url, headers)
        .with_cache_gate(Arc::clone(cache_gate))
        .with_auth_refresh(
            auth_store.clone(),
            auth.env_name,
            cache_key,
            proto,
            auth.account_id,
            auth.expires_at,
        );

    let req_seq = AtomicU64::new(1);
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

    let max_tokens = output_limit
        .map(|lim| lim.clamp(4_096, 32_768))
        .unwrap_or(16_384);

    let mut engine = AgentEngine::new_with_memory(
        AgentConfig {
            provider,
            model,
            cwd: opts.cwd.clone(),
            user_agents_path: opts.user_agents_path.clone(),
            user_skill_dir: opts.user_skill_dir.clone(),
            session_id: opts.session_id.clone(),
            session_bundle: SessionBundle::new(&opts.session_bundle_dir),
            sidecar: SidecarWriter::new(
                opts.sidecar_events_dir.clone(),
                opts.terminal_id.clone(),
                opts.generation,
            ),
            effort,
            max_tokens,
            context_window: Some(context_window),
            catalog_hints,
            permission_mode,
            permission_rules,
            plan_mode,
            read_only: false,
            worldline_candidate: std::env::var("SELT_WORLDLINE_CANDIDATE").as_deref() == Ok("1"),
            mcp_config_path: Some(mcp_ops::mcp_config_file_for(auth_store)),
            mcp_auth_path: Some(mcp_ops::mcp_auth_file_for(auth_store)),
            allow_loopback_mcp: allow_loopback_mcp(),
            subagent: SubagentRuntimeConfig {
                depth: 0,
                events_dir: opts.sidecar_events_dir.clone(),
                terminal_id: opts.terminal_id.clone(),
                active_run_id: None,
                admission_timeout_ms: None,
                fan_in_timeout_ms: None,
            },
            approve_bash: Some(approve_bash),
            cancel,
        },
        client,
        crate::prefs::default_memory_root(),
        crate::prefs::resolve_project_key_for_cwd(&opts.cwd, false),
    )
    .with_preferences_path(crate::prefs::default_preferences_path());
    engine.steering = steering.clone();
    engine.mid_turn_inbox = mid_turn_inbox.clone();
    engine.set_live_permission_sync(live_permissions.mode, live_permissions.rules_dirty);
    engine.set_live_context_window(live_context_window);
    if let Some(cat) = rate_catalog {
        engine.set_rate_catalog(Arc::clone(cat));
    }
    let _ = engine.replay_existing();
    Ok((engine, route_key))
}

#[allow(clippy::too_many_arguments)]
fn run_engine_actor(
    cmd_rx: mpsc::Receiver<EngineCmd>,
    auth_store: AuthStore,
    opts: InteractiveLaunchOpts,
    bg_tx: BgSender,
    steering: SteeringQueue,
    mid_turn_inbox: MidTurnInboxQueue,
    turn_active: Arc<AtomicBool>,
    live_permissions: LivePermissionSync,
    live_context_window: Arc<AtomicU64>,
) {
    let mut engine: Option<AgentEngine<UreqProviderClient>> = None;
    let mut active_route: Option<RouteKey> = None;
    let mut rate_catalog: Option<Arc<RateCatalog>> = None;
    let cache_gate = Arc::new(CacheCapabilityGate::new());

    while let Ok(cmd) = cmd_rx.recv() {
        match cmd {
            EngineCmd::Shutdown => break,
            EngineCmd::RefreshMcp => {
                if let Some(ref mut eng) = engine {
                    eng.reconnect_mcp_servers();
                }
            }
            EngineCmd::InvalidateAuth => {
                engine = None;
                active_route = None;
            }
            EngineCmd::ResetEngine => {
                crate::tools::preview::clear_session_approved_origins(Some(&opts.session_id));
                engine = None;
                active_route = None;
            }
            EngineCmd::SetRateCatalog(cat) => {
                if let Some(ref mut eng) = engine {
                    eng.set_rate_catalog(Arc::clone(&cat));
                }
                rate_catalog = Some(cat);
            }
            EngineCmd::CompactNow(job) => {
                let want_proto = job.catalog_hints.resolve_protocol(job.provider, &job.model);
                let base_matches = route_matches_active(
                    active_route.as_ref(),
                    &auth_store,
                    job.provider,
                    want_proto,
                );
                if !base_matches || engine.is_none() {
                    match build_engine_for_route(
                        &auth_store,
                        &opts,
                        &bg_tx,
                        &steering,
                        &mid_turn_inbox,
                        rate_catalog.as_ref(),
                        &cache_gate,
                        EngineBuildParams {
                            provider: job.provider,
                            model: job.model,
                            effort: job.effort,
                            context_window: job.context_window,
                            output_limit: job.output_limit,
                            catalog_hints: job.catalog_hints,
                            permission_mode: job.permission_mode,
                            live_permissions: live_permissions.clone(),
                            live_context_window: Arc::clone(&live_context_window),
                            permission_rules: job.permission_rules,
                            plan_mode: job.plan_mode,
                            cancel: job.cancel,
                        },
                    ) {
                        Ok((eng, rk)) => {
                            engine = Some(eng);
                            active_route = Some(rk);
                        }
                        Err(e) => {
                            let _ = bg_tx.send(BgWorkerMsg::CompactFinished(Err(e)));
                            continue;
                        }
                    }
                } else if let Some(ref mut eng) = engine {
                    let max_tokens = job
                        .output_limit
                        .map(|lim| lim.clamp(4_096, 32_768))
                        .unwrap_or(16_384);
                    eng.set_max_tokens(max_tokens);
                    eng.update_turn_config(TurnConfigUpdate {
                        model: job.model,
                        effort: job.effort,
                        context_window: Some(job.context_window),
                        catalog_hints: job.catalog_hints,
                        permission_mode: job.permission_mode,
                        permission_rules: job.permission_rules,
                        plan_mode: job.plan_mode,
                        cancel: job.cancel,
                    });
                }
                let res = engine
                    .as_mut()
                    .ok_or_else(|| "engine unavailable".to_string())
                    .and_then(|eng| {
                        eng.sync_bundle_if_newer()?;
                        eng.compact_now()
                    });
                if res.is_ok() {
                    crate::tools::fs_tools::clear_injected_path_rules(
                        Some(&opts.session_id),
                        Some(&opts.cwd),
                    );
                }
                let _ = bg_tx.send(BgWorkerMsg::CompactFinished(res));
            }
            EngineCmd::RunPrompt(job) => {
                turn_active.store(true, Ordering::Release);
                let want_proto = job.catalog_hints.resolve_protocol(job.provider, &job.model);
                let base_matches = route_matches_active(
                    active_route.as_ref(),
                    &auth_store,
                    job.provider,
                    want_proto,
                );

                if !base_matches || engine.is_none() {
                    match build_engine_for_route(
                        &auth_store,
                        &opts,
                        &bg_tx,
                        &steering,
                        &mid_turn_inbox,
                        rate_catalog.as_ref(),
                        &cache_gate,
                        EngineBuildParams {
                            provider: job.provider,
                            model: job.model,
                            effort: job.effort,
                            context_window: job.context_window,
                            output_limit: job.output_limit,
                            catalog_hints: job.catalog_hints,
                            permission_mode: job.permission_mode,
                            live_permissions: live_permissions.clone(),
                            live_context_window: Arc::clone(&live_context_window),
                            permission_rules: job.permission_rules,
                            plan_mode: job.plan_mode,
                            cancel: job.cancel,
                        },
                    ) {
                        Ok((eng, rk)) => {
                            engine = Some(eng);
                            active_route = Some(rk);
                        }
                        Err(e) => {
                            turn_active.store(false, Ordering::Release);
                            let _ = bg_tx.send(BgWorkerMsg::Finished(Err(e)));
                            continue;
                        }
                    }
                } else if let Some(ref mut eng) = engine {
                    let max_tokens = job
                        .output_limit
                        .map(|lim| lim.clamp(4_096, 32_768))
                        .unwrap_or(16_384);
                    eng.set_max_tokens(max_tokens);
                    eng.update_turn_config(TurnConfigUpdate {
                        model: job.model,
                        effort: job.effort,
                        context_window: Some(job.context_window),
                        catalog_hints: job.catalog_hints,
                        permission_mode: job.permission_mode,
                        permission_rules: job.permission_rules,
                        plan_mode: job.plan_mode,
                        cancel: job.cancel,
                    });
                }

                let res = if let Some(ref mut eng) = engine {
                    match eng.sync_bundle_if_newer() {
                        Ok(()) => {
                            if !job.completed_subagents.is_empty()
                                && eng.reconcile_completed_subagent_inbox_messages(
                                    &job.completed_subagents,
                                ) > 0
                            {
                                let _ = bg_tx.send(BgWorkerMsg::EngineEvent(
                                    EngineEvent::SubagentCount(eng.active_subagent_count()),
                                ));
                            }
                            if job.inbox_hop_messages.is_empty() {
                                eng.set_no_progress_hops(job.no_progress_hops);
                            } else {
                                eng.apply_inbox_hops(&job.inbox_hop_messages);
                            }
                            eng.run_prompt_with_images(&job.prompt, &job.images, None, &mut |ev| {
                                let _ = bg_tx.send(BgWorkerMsg::EngineEvent(ev));
                            })
                        }
                        Err(e) => Err(e),
                    }
                } else {
                    Err("engine unavailable".to_string())
                };
                turn_active.store(false, Ordering::Release);
                let _ = bg_tx.send(BgWorkerMsg::Finished(res));
            }
        }
    }
}

pub(super) fn submit_turn_to_actor(
    app: &mut TuiApp,
    prompt: String,
    bundle: &SessionBundle,
    sidecar: &SidecarWriter,
    actor: &EngineActorHandle,
    active_cancel: &mut Option<Arc<AtomicBool>>,
) {
    let Some(provider) = app.provider else {
        app.push_system("No active provider. Run /login first.", true);
        return;
    };

    let attached = app.take_attached_images();
    let image_blocks: Vec<Value> = attached.iter().map(|i| i.to_wire_block()).collect();
    let display_prompt = if attached.is_empty() {
        prompt.clone()
    } else {
        let tags: Vec<String> = attached.iter().map(|i| i.chip_label()).collect();
        if prompt.trim().is_empty() {
            tags.join(" ")
        } else {
            format!("{}\n{prompt}", tags.join(" "))
        }
    };
    let effective_prompt = if prompt.trim().is_empty() && !attached.is_empty() {
        "Inspect the attached image(s).".to_string()
    } else {
        prompt
    };

    ops::maybe_auto_title_session(app, bundle, sidecar, &effective_prompt);
    let _ = ops::ensure_route_settings_persisted(bundle, app.provider, &app.model, app.effort);
    app.push_user(&display_prompt);
    app.busy = true;
    let cancel = Arc::new(AtomicBool::new(false));
    *active_cancel = Some(Arc::clone(&cancel));

    let matched_model = app
        .catalogs
        .get(&provider)
        .and_then(|list| find_catalog_model(list, &app.model));
    let output_limit = matched_model.and_then(|m| m.output_limit);
    let catalog_hints = matched_model
        .map(CatalogRouteHints::from_model)
        .unwrap_or_default();
    let permission_rules = ops::load_project_permission_rules(&app.cwd);
    actor.set_permission_mode(app.permission_mode);
    actor.set_context_window(app.context_window);

    let _ = actor
        .cmd_tx
        .send(EngineCmd::RunPrompt(Box::new(RunPromptJob {
            prompt: effective_prompt,
            images: image_blocks,
            completed_subagents: Vec::new(),
            inbox_hop_messages: Vec::new(),
            no_progress_hops: 0,
            provider,
            model: app.model.clone(),
            effort: app.effort,
            context_window: app.context_window,
            output_limit,
            catalog_hints,
            permission_mode: app.permission_mode,
            permission_rules,
            plan_mode: app.plan_mode,
            cancel,
        })));
}

pub(super) fn max_inbox_batch_hop(msgs: &[SessionInboxMessage]) -> u8 {
    apply_inbox_batch_hop(0, msgs)
}

pub(super) fn spawn_session_inbox_watcher(
    events_dir: PathBuf,
    terminal_id: String,
    bg_tx: BgSender,
    stop: Arc<AtomicBool>,
) {
    let _ = std::thread::Builder::new()
        .name("selt-inbox-watch".into())
        .spawn(move || {
            sweep_stale_session_inbox_claims(&events_dir, &terminal_id);
            let claimer_id = format!("tui-{}", std::process::id());
            while !stop.load(Ordering::Relaxed) {
                if has_unread_session_inbox(&events_dir, &terminal_id) {
                    let msgs = drain_session_inbox(&events_dir, &terminal_id, &claimer_id);
                    if !msgs.is_empty() && bg_tx.send(BgWorkerMsg::InboxMessages(msgs)).is_err() {
                        break;
                    }
                }
                for _ in 0..4 {
                    if stop.load(Ordering::Relaxed) {
                        return;
                    }
                    std::thread::sleep(Duration::from_millis(50));
                }
            }
        });
}

pub(super) fn submit_inbox_turn_to_actor(
    app: &mut TuiApp,
    msgs: Vec<(SessionInboxMessage, bool)>,
    actor: &EngineActorHandle,
    active_cancel: &mut Option<Arc<AtomicBool>>,
) {
    let Some(provider) = app.provider else {
        app.push_system("No active provider. Run /login first.", true);
        return;
    };

    for (msg, notice_printed) in &msgs {
        if !*notice_printed {
            app.push_incoming_session_message(msg);
        }
    }
    let raw_msgs: Vec<SessionInboxMessage> = msgs.into_iter().map(|(m, _)| m).collect();
    let completed_subagents: Vec<SessionInboxMessage> = raw_msgs
        .iter()
        .filter(|m| {
            matches!(
                m.kind,
                SessionInboxKind::SubagentCompleted | SessionInboxKind::HandoffCompleted
            ) || (m.kind == SessionInboxKind::TaskUnblocked && !m.touched_paths.is_empty())
        })
        .cloned()
        .collect();
    let prompt = format_inbox_messages_for_prompt(&raw_msgs);
    let no_progress_hops = max_inbox_batch_hop(&raw_msgs);

    app.busy = true;
    let cancel = Arc::new(AtomicBool::new(false));
    *active_cancel = Some(Arc::clone(&cancel));

    let matched_model = app
        .catalogs
        .get(&provider)
        .and_then(|list| find_catalog_model(list, &app.model));
    let output_limit = matched_model.and_then(|m| m.output_limit);
    let catalog_hints = matched_model
        .map(CatalogRouteHints::from_model)
        .unwrap_or_default();
    let permission_rules = ops::load_project_permission_rules(&app.cwd);
    actor.set_permission_mode(app.permission_mode);
    actor.set_context_window(app.context_window);

    let _ = actor
        .cmd_tx
        .send(EngineCmd::RunPrompt(Box::new(RunPromptJob {
            prompt,
            images: Vec::new(),
            completed_subagents,
            inbox_hop_messages: raw_msgs,
            no_progress_hops,
            provider,
            model: app.model.clone(),
            effort: app.effort,
            context_window: app.context_window,
            output_limit,
            catalog_hints,
            permission_mode: app.permission_mode,
            permission_rules,
            plan_mode: app.plan_mode,
            cancel,
        })));
}

pub(super) fn submit_or_steer_prompt(
    app: &mut TuiApp,
    prompt: String,
    bundle: &SessionBundle,
    sidecar: &SidecarWriter,
    actor: &EngineActorHandle,
    active_cancel: &mut Option<Arc<AtomicBool>>,
) {
    if app.busy {
        if actor.turn_active.load(Ordering::Acquire) && app.attached_images.is_empty() {
            match actor.steering.push_shared(prompt.clone()) {
                Ok(()) => {
                    app.push_user(&prompt);
                    app.push_system("(steering active turn)", false);
                    return;
                }
                Err(err) => {
                    app.push_system(format!("({err})"), true);
                    return;
                }
            }
        }
        match app.enqueue_prompt(prompt) {
            Ok(n) => app.push_system(format!("(queued #{n})"), false),
            Err(err) => app.push_system(format!("({err})"), true),
        }
        return;
    }
    submit_turn_to_actor(app, prompt, bundle, sidecar, actor, active_cancel);
}

pub(super) fn spawn_file_index_scan(cwd: &Path, bg_tx: &BgSender) {
    let dir = cwd.to_path_buf();
    let tx = bg_tx.clone();
    std::thread::spawn(move || {
        let files = crate::tui::text::index_project_files(&dir);
        let _ = tx.send(BgWorkerMsg::FileIndexLoaded(files));
    });
}

pub(super) fn spawn_rate_catalog_fetch(bg_tx: &BgSender) {
    let tx = bg_tx.clone();
    std::thread::spawn(move || {
        let cache_path = default_rate_catalog_cache_path();
        if let Some(path) = cache_path.as_deref()
            && let Some(cached) = load_cached_rate_catalog(path)
        {
            let _ = tx.send(BgWorkerMsg::RatesLoaded(Arc::new(cached)));
        }
        if let Ok(fresh) = fetch_models_dev_catalog(Duration::from_secs(5), "runtime")
            && (!fresh.rates.is_empty() || !fresh.contexts.is_empty())
        {
            if let Some(path) = cache_path.as_deref() {
                let _ = save_cached_rate_catalog(path, &fresh);
            }
            let _ = tx.send(BgWorkerMsg::RatesLoaded(Arc::new(fresh)));
        }
    });
}

pub(super) fn spawn_provider_catalog_fetch(
    auth_store: &AuthStore,
    provider: ProviderId,
    bg_tx: &BgSender,
) {
    let auth_bg = auth_store.clone();
    let tx_cat = bg_tx.clone();
    std::thread::spawn(move || {
        let (catalogs, errors) =
            match load_provider_models(&auth_bg, provider, |k| std::env::var(k).ok()) {
                Ok(list) => (BTreeMap::from([(provider, list)]), Vec::new()),
                Err(err) => (BTreeMap::new(), vec![err]),
            };
        let _ = tx_cat.send(BgWorkerMsg::CatalogLoaded {
            catalogs,
            errors,
            list_query: None,
            banner_provider: Some(provider),
        });
    });
}

pub(super) fn spawn_oauth_login_bg(
    app: &mut TuiApp,
    auth_store: &AuthStore,
    provider: ProviderId,
    mode: LoginMode,
    bg_tx: &BgSender,
    active_cancel: &mut Option<Arc<AtomicBool>>,
) {
    app.busy = true;
    let cancel = Arc::new(AtomicBool::new(false));
    *active_cancel = Some(Arc::clone(&cancel));
    let auth_path = auth_store.path().to_path_buf();
    let tx_log = bg_tx.clone();
    std::thread::spawn(move || {
        let tx_status = tx_log.clone();
        let result = auth_flow::run_oauth_login_flow(&auth_path, provider, mode, &cancel, &|s| {
            let _ = tx_status.send(BgWorkerMsg::OauthStatus(s));
        });
        let _ = tx_log.send(BgWorkerMsg::OauthFinished { provider, result });
    });
}

pub(super) fn spawn_bang_bg(
    app: &mut TuiApp,
    cmd: String,
    cwd: &Path,
    bg_tx: &BgSender,
    active_cancel: &mut Option<Arc<AtomicBool>>,
) {
    app.busy = true;
    let cancel = Arc::new(AtomicBool::new(false));
    *active_cancel = Some(Arc::clone(&cancel));
    let dir = cwd.to_path_buf();
    let tx_bg = bg_tx.clone();
    std::thread::spawn(move || {
        let (ok, output) = ops::run_bang_command_blocking(&cmd, &dir, &cancel);
        let _ = tx_bg.send(BgWorkerMsg::BangFinished { cmd, ok, output });
    });
}

pub(super) fn spawn_mcp_connect_bg(
    app: &mut TuiApp,
    auth_store: &AuthStore,
    project_root: &Path,
    bg_tx: &BgSender,
) {
    app.busy = true;
    let user_file = mcp_ops::mcp_config_file_for(auth_store);
    let auth_file = mcp_ops::mcp_auth_file_for(auth_store);
    let root = project_root.to_path_buf();
    let tx_mcp = bg_tx.clone();
    std::thread::spawn(move || {
        let allow_loopback = allow_loopback_mcp();
        let mut configs = load_mcp_configs(&user_file, allow_loopback);
        let mut seen: std::collections::BTreeSet<String> =
            configs.iter().map(|c| c.name.clone()).collect();
        for c in load_mcp_configs(&root.join(".mcp.json"), allow_loopback) {
            if seen.insert(c.name.clone()) {
                configs.push(c);
            }
        }
        let mut session = McpSession::new();
        session.connect_with_auth(&configs, &root, allow_loopback, Some(&auth_file));
        let reports = session.servers.clone();
        let notes = session.notes.clone();
        session.shutdown();
        let _ = tx_mcp.send(BgWorkerMsg::McpConnected { reports, notes });
    });
}

pub(super) fn spawn_mcp_auth_bg(
    app: &mut TuiApp,
    auth_store: &AuthStore,
    name: String,
    url: String,
    bg_tx: &BgSender,
    active_cancel: &mut Option<Arc<AtomicBool>>,
) {
    app.busy = true;
    let cancel = Arc::new(AtomicBool::new(false));
    *active_cancel = Some(Arc::clone(&cancel));
    let auth_file = mcp_ops::mcp_auth_file_for(auth_store);
    let tx_auth = bg_tx.clone();
    std::thread::spawn(move || {
        let allow_loopback = allow_loopback_mcp();
        let tx_status = tx_auth.clone();
        let name_status = name.clone();
        let result = authenticate_mcp_server(
            &auth_file,
            &url,
            allow_loopback,
            |auth_url| {
                let _ = tx_status.send(BgWorkerMsg::McpAuthStatus(format!(
                    "Open to authorize MCP '{name_status}': {auth_url}"
                )));
                auth_flow::spawn_browser(auth_url);
                Ok(())
            },
            &cancel,
            None,
        );
        let _ = tx_auth.send(BgWorkerMsg::McpAuthFinished { name, result });
    });
}

#[derive(Default)]
struct InspectorWorkerSlot {
    list_req: Option<(u64, Option<PathBuf>, Option<String>)>,
    detail_req: Option<(u64, Option<PathBuf>, InspectorDetailTarget)>,
    shutdown: bool,
}

/// Single lazily-spawned, latest-wins coalescing worker for TUI inspector I/O.
/// Prevents per-tick thread pileup, respawns if the worker thread ever exits,
/// and tags replies with monotonic generation numbers.
pub(super) struct InspectorWorker {
    bg_tx: BgSender,
    slot: Arc<(Mutex<InspectorWorkerSlot>, Condvar)>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl InspectorWorker {
    pub(super) fn new(bg_tx: BgSender) -> Self {
        Self {
            bg_tx,
            slot: Arc::new((Mutex::new(InspectorWorkerSlot::default()), Condvar::new())),
            handle: None,
        }
    }

    fn ensure_started(&mut self) -> bool {
        if self.handle.as_ref().is_some_and(|h| !h.is_finished()) {
            return true;
        }
        self.handle = None;
        let slot = Arc::clone(&self.slot);
        let tx = self.bg_tx.clone();
        match std::thread::Builder::new()
            .name("selt-tui-inspector".into())
            .spawn(move || {
                loop {
                    let (list_job, detail_job, shutdown) = {
                        let Ok(mut guard) = slot.0.lock() else {
                            return;
                        };
                        while !guard.shutdown
                            && guard.list_req.is_none()
                            && guard.detail_req.is_none()
                        {
                            let Ok(next) = slot.1.wait(guard) else {
                                return;
                            };
                            guard = next;
                        }
                        let list_job = guard.list_req.take();
                        let detail_job = guard.detail_req.take();
                        let shutdown = guard.shutdown;
                        (list_job, detail_job, shutdown)
                    };
                    if shutdown {
                        return;
                    }
                    if let Some((generation, events_dir, parent_tid)) = list_job {
                        let items =
                            load_inspector_list_sync(events_dir.as_deref(), parent_tid.as_deref());
                        if tx
                            .send(BgWorkerMsg::SubagentListLoaded { generation, items })
                            .is_err()
                        {
                            return;
                        }
                    }
                    if let Some((generation, events_dir, target)) = detail_job {
                        let result = load_inspector_detail_sync(events_dir.as_deref(), &target);
                        if tx
                            .send(BgWorkerMsg::SubagentDetailLoaded {
                                generation,
                                target,
                                result,
                            })
                            .is_err()
                        {
                            return;
                        }
                    }
                }
            }) {
            Ok(h) => {
                self.handle = Some(h);
                true
            }
            Err(_) => false,
        }
    }

    pub(super) fn is_worker_dead(&self) -> bool {
        self.handle
            .as_ref()
            .is_some_and(std::thread::JoinHandle::is_finished)
    }

    pub(super) fn request_list(
        &mut self,
        generation: u64,
        events_dir: Option<PathBuf>,
        parent_tid: Option<String>,
    ) -> bool {
        if !self.ensure_started() {
            return false;
        }
        if let Ok(mut guard) = self.slot.0.lock() {
            guard.list_req = Some((generation, events_dir, parent_tid));
            self.slot.1.notify_one();
            true
        } else {
            false
        }
    }

    pub(super) fn request_detail(
        &mut self,
        generation: u64,
        events_dir: Option<PathBuf>,
        target: InspectorDetailTarget,
    ) -> bool {
        if !self.ensure_started() {
            return false;
        }
        if let Ok(mut guard) = self.slot.0.lock() {
            guard.detail_req = Some((generation, events_dir, target));
            self.slot.1.notify_one();
            true
        } else {
            false
        }
    }
}

impl Drop for InspectorWorker {
    fn drop(&mut self) {
        if let Ok(mut guard) = self.slot.0.lock() {
            guard.shutdown = true;
            self.slot.1.notify_all();
        }
    }
}

pub(super) fn poll_pending_host_images(app: &mut TuiApp, opts: &InteractiveLaunchOpts) {
    let (Some(dir), Some(tid)) = (&opts.sidecar_events_dir, &opts.terminal_id) else {
        return;
    };
    let rem = crate::host_images::MAX_ATTACHED_IMAGES.saturating_sub(app.attached_images.len());
    if rem == 0 {
        return;
    }
    let imgs = crate::host_images::consume_pending_images(dir, tid, rem);
    let added = app.attach_images(imgs);
    if added > 0 {
        app.push_system(
            format!(
                "Attached {added} image{} ({} ready; Backspace removes).",
                if added == 1 { "" } else { "s" },
                app.attached_images.len()
            ),
            false,
        );
    }
}

pub(super) fn cleanup_on_exit(
    active_cancel: &mut Option<Arc<AtomicBool>>,
    pending_bash_replies: &mut BTreeMap<String, mpsc::Sender<bool>>,
    sidecar: &SidecarWriter,
) {
    if let Some(c) = active_cancel.take() {
        c.store(true, Ordering::Relaxed);
    }
    let pending = std::mem::take(pending_bash_replies);
    for (request_id, tx) in pending {
        sidecar.emit_intervention_resolved(&request_id);
        let _ = tx.send(false);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::front_matter::{FrontMatterDiagnostics, InstructionLoad};
    use crate::host_images::AttachedImage;
    use crate::tui::state::{TranscriptEntry, TuiSessionConfig};
    use selt_shared::session_inbox::SessionInboxKind;

    fn test_app() -> TuiApp {
        TuiApp::new(TuiSessionConfig {
            provider: Some(ProviderId::Anthropic),
            model: "claude-sonnet-4-20250514".to_string(),
            cwd: PathBuf::from("/tmp"),
            effort: EffortLevel::Medium,
            context_window: 128_000,
            permission_mode: AgentPermissionMode::Ask,
            plan_mode: false,
            diagnostics: FrontMatterDiagnostics {
                skills_discovered: 0,
                skills_omitted: 0,
                scan_capped: false,
                user_instructions: InstructionLoad::NotLoaded,
                project_instructions: InstructionLoad::NotLoaded,
            },
            skills: Vec::new(),
        })
    }

    #[test]
    fn max_inbox_batch_hop_ignores_non_session_messages_and_uses_max_hop() {
        let mut handoff = SessionInboxMessage::new(SessionInboxKind::HandoffCompleted, "done");
        handoff.hop = 4;
        let mut subagent = SessionInboxMessage::new(SessionInboxKind::SubagentCompleted, "ok");
        subagent.hop = 5;
        assert_eq!(max_inbox_batch_hop(&[handoff.clone(), subagent]), 0);

        let mut msg_low = SessionInboxMessage::new(SessionInboxKind::SessionMessage, "hi");
        msg_low.hop = 1;
        let mut msg_high = SessionInboxMessage::new(SessionInboxKind::SessionMessage, "follow up");
        msg_high.hop = 3;
        assert_eq!(max_inbox_batch_hop(&[handoff, msg_low, msg_high]), 3);
    }

    #[test]
    fn submit_inbox_turn_preserves_composer_images_and_title() {
        let (cmd_tx, cmd_rx) = mpsc::channel();
        let actor = EngineActorHandle {
            cmd_tx,
            steering: SteeringQueue::default(),
            mid_turn_inbox: MidTurnInboxQueue::default(),
            turn_active: Arc::new(AtomicBool::new(false)),
            live_permissions: LivePermissionSync::new(AgentPermissionMode::Ask),
            live_context_window: Arc::new(AtomicU64::new(0)),
            handle: None,
        };
        let mut app = test_app();
        app.composer = "draft in progress".to_string();
        app.session_title = Some("Existing Title".to_string());
        app.attached_images.push(AttachedImage {
            id: "img-1".to_string(),
            label: "shot.png".to_string(),
            mime_type: "image/png".to_string(),
            bytes_len: 128,
            data_b64: "AAAA".to_string(),
        });

        let mut msg1 = SessionInboxMessage::new(SessionInboxKind::HandoffCompleted, "finished");
        msg1.hop = 5;
        let mut msg2 = SessionInboxMessage::new(SessionInboxKind::SessionMessage, "check status");
        msg2.hop = 2;
        let expected_prompt = format_inbox_messages_for_prompt(&[msg1.clone(), msg2.clone()]);
        let mut active_cancel = None;

        submit_inbox_turn_to_actor(
            &mut app,
            vec![(msg1, false), (msg2, false)],
            &actor,
            &mut active_cancel,
        );

        assert!(app.busy);
        assert!(active_cancel.is_some());
        assert_eq!(app.composer, "draft in progress");
        assert_eq!(app.attached_images.len(), 1);
        assert_eq!(app.session_title.as_deref(), Some("Existing Title"));

        match cmd_rx.try_recv().expect("expected RunPrompt command") {
            EngineCmd::RunPrompt(job) => {
                assert_eq!(job.prompt, expected_prompt);
                assert!(job.images.is_empty());
                assert_eq!(job.no_progress_hops, 2);
            }
            _ => panic!("expected EngineCmd::RunPrompt"),
        }
    }

    #[test]
    fn submit_inbox_turn_skips_session_card_when_already_printed() {
        let (cmd_tx, cmd_rx) = mpsc::channel();
        let actor = EngineActorHandle {
            cmd_tx,
            steering: SteeringQueue::default(),
            mid_turn_inbox: MidTurnInboxQueue::default(),
            turn_active: Arc::new(AtomicBool::new(false)),
            live_permissions: LivePermissionSync::new(AgentPermissionMode::Ask),
            live_context_window: Arc::new(AtomicU64::new(0)),
            handle: None,
        };
        let mut app = test_app();

        let msg_printed =
            SessionInboxMessage::new(SessionInboxKind::SessionMessage, "already shown");
        let msg_new = SessionInboxMessage::new(SessionInboxKind::HandoffCompleted, "show me");
        let expected_header = selt_shared::session_inbox::format_inbox_card_header(&msg_new);
        let expected_prompt =
            format_inbox_messages_for_prompt(&[msg_printed.clone(), msg_new.clone()]);
        let mut active_cancel = None;

        submit_inbox_turn_to_actor(
            &mut app,
            vec![(msg_printed, true), (msg_new, false)],
            &actor,
            &mut active_cancel,
        );

        let incoming_cards: Vec<(&str, &str)> = app
            .entries
            .iter()
            .filter_map(|e| match e {
                TranscriptEntry::SessionMessage {
                    direction: crate::tui::state::SessionMessageDirection::Incoming,
                    header,
                    body,
                    ..
                } => Some((header.as_str(), body.as_str())),
                _ => None,
            })
            .collect();
        assert_eq!(incoming_cards, vec![(expected_header.as_str(), "show me")]);

        match cmd_rx.try_recv().expect("expected RunPrompt command") {
            EngineCmd::RunPrompt(job) => {
                assert_eq!(job.prompt, expected_prompt);
            }
            _ => panic!("expected EngineCmd::RunPrompt"),
        }
    }
}
