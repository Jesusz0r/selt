//! Background worker spawns for interactive `selt-agent` TUI turns, OAuth/device login,
//! live model catalog fetch, and non-blocking `!cmd` shell execution.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;

use crate::auth::AuthStore;
use crate::cache_policy::{CacheRole, cache_identity_for, cache_session_seed};
use crate::catalog::{ModelInfo, find_catalog_model, load_provider_models};
use crate::engine::{AgentConfig, AgentEngine, EngineEvent, SubagentRuntimeConfig};
use crate::mcp::client::{McpServerReport, McpSession};
use crate::mcp::config::{allow_loopback_mcp, load_mcp_configs};
use crate::mcp::oauth::authenticate_mcp_server;
use crate::protocol::client::UreqProviderClient;
use crate::providers::{HeaderOptions, LoginMode, ProviderId, provider_headers, provider_protocol};
use crate::session::SessionBundle;
use crate::sidecar::SidecarWriter;
use crate::tui::InteractiveLaunchOpts;
use crate::tui::auth_flow;
use crate::tui::mcp_ops;
use crate::tui::ops;
use crate::tui::state::TuiApp;

pub(super) enum BgWorkerMsg {
    EngineEvent(EngineEvent),
    Finished(Result<(u64, u64, Option<f64>, String, String), String>),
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
}

pub(super) fn spawn_turn_worker(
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
    let context_window = app.context_window;
    let cached_endpoints: Vec<String> = app
        .catalogs
        .get(&provider)
        .and_then(|list| find_catalog_model(list, &model))
        .map(|m| m.supported_endpoints.clone())
        .unwrap_or_default();
    let perm_mode = app.permission_mode;
    let permission_rules = ops::load_project_permission_rules(&app.cwd);
    let plan_mode = app.plan_mode;
    let cwd = app.cwd.clone();
    let session_id = opts.session_id.clone();
    let bundle_dir = opts.session_bundle_dir.clone();
    let sidecar_dir = opts.sidecar_events_dir.clone();
    let terminal_id = opts.terminal_id.clone();
    let generation = opts.generation;
    let user_agents_path = opts.user_agents_path.clone();
    let user_skill_dir = opts.user_skill_dir.clone();
    let mcp_config_path = Some(mcp_ops::mcp_config_file_for(auth_store));
    let mcp_auth_path = Some(mcp_ops::mcp_auth_file_for(auth_store));
    let allow_loopback = allow_loopback_mcp();
    let subagent = SubagentRuntimeConfig {
        depth: 0,
        events_dir: sidecar_dir.clone(),
        terminal_id: terminal_id.clone(),
        active_run_id: None,
        admission_timeout_ms: None,
    };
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

    let auth_store_bg = auth_store.clone();
    *worker_handle = Some(std::thread::spawn(move || {
        let endpoint_refs: Vec<&str> = cached_endpoints.iter().map(String::as_str).collect();
        let proto = provider_protocol(
            provider,
            &model,
            (!endpoint_refs.is_empty()).then_some(endpoint_refs.as_slice()),
        );
        let cache_key = cache_identity_for(
            &cache_session_seed(Some(&session_id)),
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
        let client = UreqProviderClient::new(provider, auth.base_url, headers).with_auth_refresh(
            auth_store_bg,
            auth.env_name,
            cache_key,
            proto,
            auth.account_id,
            auth.expires_at,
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
                context_window: Some(context_window),
                permission_mode: perm_mode,
                permission_rules,
                plan_mode,
                read_only: false,
                worldline_candidate: false,
                mcp_config_path,
                mcp_auth_path,
                allow_loopback_mcp: allow_loopback,
                subagent,
                approve_bash: Some(approve_bash),
                cancel,
            },
            client,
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

pub(super) fn submit_or_queue_prompt(
    app: &mut TuiApp,
    prompt: String,
    auth_store: &AuthStore,
    opts: &InteractiveLaunchOpts,
    bg_tx: &mpsc::Sender<BgWorkerMsg>,
    active_cancel: &mut Option<Arc<AtomicBool>>,
    worker_handle: &mut Option<std::thread::JoinHandle<()>>,
) {
    if app.busy {
        match app.enqueue_prompt(prompt) {
            Ok(n) => app.push_system(format!("(queued #{n})"), false),
            Err(err) => app.push_system(format!("({err})"), true),
        }
        return;
    }
    spawn_turn_worker(
        app,
        prompt,
        auth_store,
        opts,
        bg_tx,
        active_cancel,
        worker_handle,
    );
}

pub(super) fn spawn_provider_catalog_fetch(
    auth_store: &AuthStore,
    provider: ProviderId,
    bg_tx: &mpsc::Sender<BgWorkerMsg>,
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
    bg_tx: &mpsc::Sender<BgWorkerMsg>,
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
    bg_tx: &mpsc::Sender<BgWorkerMsg>,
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
    bg_tx: &mpsc::Sender<BgWorkerMsg>,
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
    bg_tx: &mpsc::Sender<BgWorkerMsg>,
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
