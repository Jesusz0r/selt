//! CLI entry point for `selt-agent` (`--prefix-measure`, `--doctor`, `-p`/`--print`).
#![forbid(unsafe_code)]

use std::env;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use selt_shared::permissions::{AgentPermissionMode, sanitize_permission_mode};
use serde_json::Value;

use selt_agent::auth::{AuthStore, default_auth_path};
use selt_agent::cache_policy::{
    CacheRole, cache_identity_for, cache_session_seed, resolve_route_cache_flags,
};
use selt_agent::engine::{AgentConfig, AgentEngine, EngineEvent, SubagentRuntimeConfig};
use selt_agent::front_matter::{FrontMatterOpts, build_frozen_system};
use selt_agent::host::visible_assistant_text;
use selt_agent::mcp::config::allow_loopback_mcp;
use selt_agent::models::{EffortLevel, clamp_effort, supported_effort_levels};
use selt_agent::projection::WireMessage;
use selt_agent::protocol::client::{ProviderTransport, UreqProviderClient};
use selt_agent::protocol::wire::{StopReason, TurnRequestParams};
use selt_agent::providers::{
    HeaderOptions, ProviderId, provider_definition, provider_headers, provider_protocol,
};
use selt_agent::session::{MessageRole, SessionBundle};
use selt_agent::sidecar::SidecarWriter;
use selt_agent::subagents::{
    MAX_SUBAGENT_RESULT_CHARS, SubagentResultFrame, format_subagent_result_frame,
    parse_permission_mode, parse_protocol_str, read_subagent_task_file,
    resolve_subagent_permission_mode, truncate_utf8,
};

fn default_max_tokens(effort: EffortLevel) -> u64 {
    if effort == EffortLevel::Off {
        16_384
    } else {
        32_768
    }
}

fn default_user_paths() -> (Option<PathBuf>, Option<PathBuf>) {
    let Some(home) = env::var_os("HOME").filter(|h| !h.is_empty()) else {
        return (None, None);
    };
    let agents = PathBuf::from(&home).join(".agents");
    (Some(agents.join("AGENTS.md")), Some(agents.join("skills")))
}

fn emit_stdout_line(text: &str) -> ExitCode {
    match selt_shared::println_stdout_safe(text) {
        Ok(_) => ExitCode::SUCCESS,
        Err(err) => {
            selt_shared::println_stderr_safe(&format!("error: stdout write failed: {err}"));
            ExitCode::from(1)
        }
    }
}

fn print_help() -> ExitCode {
    let text = format!(
        "selt-agent {}\n\
         Usage:\n\
         \x20 selt-agent --prefix-measure [dir]       Measure deterministic Zone 1 byte breakdown\n\
         \x20 selt-agent --doctor [dir]               Print frozen front-matter & skill diagnostics\n\
         \x20 selt-agent -p <prompt> [options]        Run one headless prompt and print output\n\
         \x20   --provider <id>                       Provider id (default: first authenticated)\n\
         \x20   --model <id>                          Model id override\n\
         \x20   --cwd <dir>                           Project working directory\n\
         \x20   --effort <level>                      off|minimal|low|medium|high|xhigh|max\n\
         \x20   --permissions <mode>                  ask|dangerous|always\n\
         \x20 selt-agent --complete [prompt]          Single-turn summary completion (reads stdin if omitted)\n\
         \x20 selt-agent --version                    Print binary version",
        env!("CARGO_PKG_VERSION")
    );
    emit_stdout_line(&text)
}

fn run_prefix_measure(dir: PathBuf) -> ExitCode {
    let (user_agents_path, user_skill_dir) = default_user_paths();
    let memory_root = selt_agent::prefs::default_memory_root();
    let project_key = selt_agent::prefs::resolve_project_key_for_cwd(&dir, false);
    let frozen = build_frozen_system(&FrontMatterOpts {
        cwd: dir,
        user_agents_path,
        user_skill_dir,
        date_override: None,
        include_probes: false,
        memory_root,
        project_key,
    });
    let mut lines = vec![format!("System UTF-8 bytes: {}", frozen.system.len())];
    for section in [
        "identity",
        "environment",
        "user_instructions",
        "skill_index",
        "project_instructions",
        "memory_index",
    ] {
        let bytes = frozen.section_bytes.get(section).copied().unwrap_or(0);
        lines.push(format!("  {section}: {bytes}"));
    }
    lines.push(format!(
        "  skills discovered: {}, omitted: {}, scan_capped: {}",
        frozen.diagnostics.skills_discovered,
        frozen.diagnostics.skills_omitted,
        frozen.diagnostics.scan_capped
    ));
    emit_stdout_line(&lines.join("\n"))
}

fn run_doctor(dir: PathBuf) -> ExitCode {
    let (user_agents_path, user_skill_dir) = default_user_paths();
    let memory_root = selt_agent::prefs::default_memory_root();
    let project_key = selt_agent::prefs::resolve_project_key_for_cwd(&dir, false);
    let (memories_user, memories_project) = match memory_root.as_deref() {
        Some(root) => (
            selt_shared::memory::list_memories(
                root,
                Some(selt_shared::memory::MemoryScope::User),
                None,
            )
            .len(),
            selt_shared::memory::list_memories(
                root,
                Some(selt_shared::memory::MemoryScope::Project),
                project_key.as_deref(),
            )
            .len(),
        ),
        None => (0, 0),
    };
    let frozen = build_frozen_system(&FrontMatterOpts {
        cwd: dir,
        user_agents_path,
        user_skill_dir,
        date_override: None,
        include_probes: false,
        memory_root,
        project_key,
    });
    let report = format!(
        "selt-agent doctor:\n\
         \x20 user_instructions: {}\n\
         \x20 project_instructions: {}\n\
         \x20 skills_discovered: {}\n\
         \x20 skills_omitted: {}\n\
         \x20 scan_capped: {}\n\
         \x20 memories_user: {memories_user}\n\
         \x20 memories_project: {memories_project}",
        frozen.diagnostics.user_instructions.as_str(),
        frozen.diagnostics.project_instructions.as_str(),
        frozen.diagnostics.skills_discovered,
        frozen.diagnostics.skills_omitted,
        frozen.diagnostics.scan_capped,
    );
    emit_stdout_line(&report)
}

fn run_print_prompt(args: &[String]) -> ExitCode {
    let mut prompt: Option<String> = None;
    let mut provider_opt: Option<String> = None;
    let mut model_opt: Option<String> = None;
    let mut cwd = env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let mut effort = EffortLevel::Medium;
    let mut perm_mode = AgentPermissionMode::Ask;

    let mut idx = 0usize;
    while idx < args.len() {
        match args[idx].as_str() {
            "-p" | "--print" => {
                idx += 1;
                prompt = args.get(idx).cloned();
            }
            "--provider" => {
                idx += 1;
                provider_opt = args.get(idx).cloned();
            }
            "--model" => {
                idx += 1;
                model_opt = args.get(idx).cloned();
            }
            "--cwd" => {
                idx += 1;
                if let Some(d) = args.get(idx) {
                    cwd = PathBuf::from(d);
                }
            }
            "--effort" => {
                idx += 1;
                if let Some(e) = args.get(idx).and_then(|s| EffortLevel::parse(s)) {
                    effort = e;
                }
            }
            "--permissions" => {
                idx += 1;
                if let Some(p) = args.get(idx) {
                    perm_mode = sanitize_permission_mode(
                        Some(&Value::String(p.clone())),
                        AgentPermissionMode::Ask,
                    );
                }
            }
            other if !other.starts_with('-') && prompt.is_none() => {
                prompt = Some(other.to_string());
            }
            _ => {}
        }
        idx += 1;
    }

    let Some(prompt_text) = prompt.filter(|s| !s.trim().is_empty()) else {
        selt_shared::println_stderr_safe("error: -p/--print requires a non-empty prompt");
        return ExitCode::from(2);
    };

    let Some(auth_path) = default_auth_path() else {
        selt_shared::println_stderr_safe("error: HOME not set; cannot locate auth store");
        return ExitCode::from(1);
    };
    let store = AuthStore::new(auth_path);
    let env_lookup = |k: &str| env::var(k).ok();
    let provider = match provider_opt.as_deref() {
        Some(raw) => match ProviderId::from_id(raw) {
            Some(id) => id,
            None => {
                selt_shared::println_stderr_safe(&format!("error: unsupported provider '{raw}'"));
                return ExitCode::from(2);
            }
        },
        None => match store.first_authenticated_provider(env_lookup) {
            Some(id) => id,
            None => {
                selt_shared::println_stderr_safe("error: no authenticated provider found");
                return ExitCode::from(1);
            }
        },
    };

    let auth = match store.resolve_credential(provider, env_lookup) {
        Ok(a) => a,
        Err(e) => {
            selt_shared::println_stderr_safe(&format!("error: {e}"));
            return ExitCode::from(1);
        }
    };

    let def = provider_definition(provider);
    let model = model_opt.unwrap_or_else(|| def.default_models.main.to_string());
    let protocol = provider_protocol(provider, &model, None);
    let session_id = env::var("SELT_CORE_SESSION_ID")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
    let cache_key = cache_identity_for(
        &cache_session_seed(Some(&session_id)),
        CacheRole::Main,
        provider,
        protocol,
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
            protocol: Some(protocol),
            codex_turn_state: None,
        },
    );
    let client = UreqProviderClient::new(provider, auth.base_url, headers).with_auth_refresh(
        store,
        auth.env_name,
        cache_key,
        protocol,
        auth.account_id,
        auth.expires_at,
    );

    let (user_agents_path, user_skill_dir) = default_user_paths();
    let explicit_bundle = session_bundle_dir_from_env();
    let is_temp_bundle = explicit_bundle.is_none();
    let bundle_dir = explicit_bundle
        .unwrap_or_else(|| env::temp_dir().join(format!("selt-agent-print-{session_id}")));
    let agent_home_dir = default_auth_path().and_then(|p| p.parent().map(Path::to_path_buf));
    let permission_rules = selt_agent::tui::load_project_permission_rules(&cwd);
    let mem_cwd = cwd.clone();
    let cancel = Arc::new(AtomicBool::new(false));
    let mut engine = AgentEngine::new_with_memory(
        AgentConfig {
            provider,
            model,
            cwd,
            user_agents_path,
            user_skill_dir,
            session_id,
            session_bundle: SessionBundle::new(&bundle_dir),
            sidecar: SidecarWriter::noop(),
            effort,
            max_tokens: default_max_tokens(effort),
            context_window: None,
            catalog_hints: Default::default(),
            permission_mode: perm_mode,
            permission_rules,
            plan_mode: false,
            read_only: false,
            worldline_candidate: env::var("SELT_WORLDLINE_CANDIDATE").as_deref() == Ok("1"),
            mcp_config_path: agent_home_dir.as_ref().map(|d| d.join("mcp.json")),
            mcp_auth_path: agent_home_dir.as_ref().map(|d| d.join("mcp-auth.json")),
            allow_loopback_mcp: allow_loopback_mcp(),
            subagent: SubagentRuntimeConfig::default(),
            approve_bash: None,
            cancel: Arc::clone(&cancel),
        },
        client,
        selt_agent::prefs::default_memory_root(),
        selt_agent::prefs::resolve_project_key_for_cwd(&mem_cwd, false),
    )
    .with_preferences_path(selt_agent::prefs::default_preferences_path());

    if let Some(cat) = selt_agent::rates::load_default_cached_rate_catalog() {
        engine.set_rate_catalog(Arc::new(cat));
    }

    if env::var("SELT_CORE_RESUME").as_deref() == Ok("1") {
        let _ = engine.replay_existing();
    }

    let mut stdout_closed = false;
    let mut stdout_err: Option<std::io::Error> = None;
    let result = engine.run_prompt(&prompt_text, None, &mut |ev| {
        if let EngineEvent::TextDelta(t) = ev
            && !stdout_closed
            && stdout_err.is_none()
        {
            match selt_shared::print_stdout_safe(&t) {
                Ok(true) => {}
                Ok(false) => {
                    stdout_closed = true;
                    cancel.store(true, std::sync::atomic::Ordering::Relaxed);
                }
                Err(err) => {
                    stdout_err = Some(err);
                    cancel.store(true, std::sync::atomic::Ordering::Relaxed);
                }
            }
        }
    });
    if is_temp_bundle {
        let _ = std::fs::remove_dir_all(&bundle_dir);
    }

    if let Some(err) = stdout_err {
        selt_shared::println_stderr_safe(&format!("error: stdout write failed: {err}"));
        return ExitCode::from(1);
    }
    if stdout_closed {
        return ExitCode::SUCCESS;
    }

    match result {
        Ok(summary) => {
            if let Err(err) = selt_shared::println_stdout_safe("") {
                selt_shared::println_stderr_safe(&format!("error: stdout write failed: {err}"));
                return ExitCode::from(1);
            }
            if summary.status == "success" {
                ExitCode::SUCCESS
            } else {
                selt_shared::println_stderr_safe(&format!(
                    "settled: {} ({:?})",
                    summary.status, summary.critical_class
                ));
                ExitCode::from(1)
            }
        }
        Err(err) => {
            selt_shared::println_stderr_safe(&format!("error: {err}"));
            ExitCode::from(1)
        }
    }
}

fn session_bundle_dir_from_env() -> Option<PathBuf> {
    let raw = env::var("SELT_CORE_SESSION_FILE").ok()?;
    let p = PathBuf::from(raw.trim());
    let current = p.parent()?;
    if current.file_name().and_then(|n| n.to_str()) == Some("current") {
        return current.parent().map(Path::to_path_buf);
    }
    None
}

fn run_interactive(args: &[String]) -> ExitCode {
    let mut provider_override = None;
    let mut model_override = None;
    let mut cwd = env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let mut effort = EffortLevel::Medium;
    let mut effort_explicit = false;
    let mut permission_mode = AgentPermissionMode::Ask;
    let mut hide_thinking = false;

    let mut idx = 0usize;
    while idx < args.len() {
        match args[idx].as_str() {
            "--provider" => {
                idx += 1;
                if let Some(p) = args.get(idx).and_then(|s| ProviderId::from_id(s)) {
                    provider_override = Some(p);
                }
            }
            "--model" => {
                idx += 1;
                model_override = args.get(idx).cloned();
            }
            "--cwd" => {
                idx += 1;
                if let Some(d) = args.get(idx) {
                    cwd = PathBuf::from(d);
                }
            }
            "--effort" => {
                idx += 1;
                if let Some(e) = args.get(idx).and_then(|s| EffortLevel::parse(s)) {
                    effort = e;
                    effort_explicit = true;
                }
            }
            "--permissions" => {
                idx += 1;
                if let Some(p) = args.get(idx) {
                    permission_mode = sanitize_permission_mode(
                        Some(&Value::String(p.clone())),
                        AgentPermissionMode::Ask,
                    );
                }
            }
            "--hide-thinking" => {
                hide_thinking = true;
            }
            other => {
                selt_shared::println_stderr_safe(&format!("unknown argument: {other}"));
                let _ = print_help();
                return ExitCode::from(2);
            }
        }
        idx += 1;
    }

    if provider_override.is_none()
        && let Ok(raw) = env::var("SELT_CORE_PROVIDER")
        && let Some(p) = ProviderId::from_id(raw.trim())
    {
        provider_override = Some(p);
    }
    if model_override.is_none()
        && let Ok(raw) = env::var("SELT_CORE_MODEL")
    {
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            if let Some((prov_str, leaf)) = trimmed.split_once('/')
                && let Some(p) = ProviderId::from_id(prov_str)
                && !leaf.trim().is_empty()
                && (provider_override.is_none() || provider_override == Some(p))
            {
                if provider_override.is_none() {
                    provider_override = Some(p);
                }
                model_override = Some(leaf.trim().to_string());
            } else {
                model_override = Some(trimmed.to_string());
            }
        }
    }
    if !effort_explicit
        && let Ok(raw) = env::var("SELT_CORE_EFFORT")
        && let Some(e) = EffortLevel::parse(raw.trim())
    {
        effort = e;
    }

    let session_id = env::var("SELT_CORE_SESSION_ID")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
    let explicit_bundle = session_bundle_dir_from_env();
    let is_temp = explicit_bundle.is_none();
    let session_bundle_dir = explicit_bundle
        .unwrap_or_else(|| env::temp_dir().join(format!("selt-agent-tui-{session_id}")));
    let sidecar_events_dir = env::var_os("SELT_EVENTS_DIR")
        .filter(|s| !s.is_empty())
        .map(PathBuf::from);
    let terminal_id = env::var("SELT_TERMINAL_ID").ok().filter(|s| !s.is_empty());
    let generation = env::var("SELT_GENERATION")
        .ok()
        .and_then(|s| s.parse::<u64>().ok())
        .unwrap_or(1);
    let resume = env::var("SELT_CORE_RESUME").as_deref() == Ok("1");
    let initial_session_title = env::var("SELT_SESSION_TITLE")
        .ok()
        .and_then(|s| selt_shared::session_meta::normalize_session_name(&s));
    let (user_agents_path, user_skill_dir) = default_user_paths();

    let res = selt_agent::tui::run_interactive_tui(selt_agent::tui::InteractiveLaunchOpts {
        cwd,
        provider_override,
        model_override,
        effort,
        permission_mode,
        hide_thinking,
        session_bundle_dir: session_bundle_dir.clone(),
        session_id,
        initial_session_title,
        resume,
        sidecar_events_dir,
        terminal_id,
        generation,
        auth_store_path: None,
        user_agents_path,
        user_skill_dir,
    });
    if is_temp {
        let _ = std::fs::remove_dir_all(&session_bundle_dir);
    }
    if selt_shared::tty::termination_signal_received() {
        return ExitCode::from(143);
    }
    match res {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            selt_shared::println_stderr_safe(&format!("error: {err}"));
            ExitCode::from(1)
        }
    }
}

fn emit_subagent_frame_code(frame: SubagentResultFrame, err_code: u8) -> ExitCode {
    let rendered = format!("\n{}", format_subagent_frame_safe(frame.clone()));
    if let Err(err) = selt_shared::println_stdout_safe(&rendered) {
        selt_shared::println_stderr_safe(&format!("error: stdout write failed: {err}"));
        return ExitCode::from(1);
    }
    if frame.ok {
        ExitCode::SUCCESS
    } else {
        ExitCode::from(err_code)
    }
}

fn emit_subagent_frame(frame: SubagentResultFrame) -> ExitCode {
    emit_subagent_frame_code(frame, 1)
}

fn format_subagent_frame_safe(frame: SubagentResultFrame) -> String {
    format_subagent_result_frame(&frame)
}

fn collect_subagent_trace_secrets(active_token: &str) -> Vec<String> {
    let mut secrets: Vec<String> = Vec::new();
    let mut push_secret = |raw: &str| {
        let trimmed = raw.trim();
        if trimmed.len() >= 8 && !secrets.iter().any(|s| s == trimmed) {
            secrets.push(trimmed.to_string());
        }
    };
    push_secret(active_token);
    for key in [
        "ANTHROPIC_API_KEY",
        "OPENAI_API_KEY",
        "GEMINI_API_KEY",
        "GOOGLE_API_KEY",
        "XAI_API_KEY",
        "OPENROUTER_API_KEY",
        "OPENCODE_API_KEY",
        "GH_TOKEN",
        "GITHUB_TOKEN",
    ] {
        if let Ok(val) = env::var(key) {
            push_secret(&val);
        }
    }
    secrets.sort_by_key(|s| std::cmp::Reverse(s.len()));
    secrets
}

fn scrub_trace_secrets(input: &str, secrets: &[String]) -> String {
    if secrets.is_empty() || input.is_empty() {
        return input.to_string();
    }
    let mut out = input.to_string();
    for secret in secrets {
        if out.contains(secret.as_str()) {
            out = out.replace(secret.as_str(), "[REDACTED]");
        }
    }
    out
}

fn run_subagent_task(task_path_raw: &str) -> ExitCode {
    let task_path = PathBuf::from(task_path_raw);
    let task = match read_subagent_task_file(&task_path) {
        Ok(t) => t,
        Err(err) => {
            return emit_subagent_frame_code(
                SubagentResultFrame {
                    ok: false,
                    result: None,
                    error: Some(err),
                    usage: None,
                },
                2,
            );
        }
    };
    let Some(provider) = ProviderId::from_id(&task.provider) else {
        return emit_subagent_frame(SubagentResultFrame {
            ok: false,
            result: None,
            error: Some(format!("unsupported provider '{}'", task.provider)),
            usage: None,
        });
    };
    let Some(auth_path) = default_auth_path() else {
        return emit_subagent_frame(SubagentResultFrame {
            ok: false,
            result: None,
            error: Some("HOME not set; cannot locate auth store".into()),
            usage: None,
        });
    };
    let store = AuthStore::new(auth_path);
    let env_lookup = |k: &str| env::var(k).ok();
    let auth = match store.resolve_credential(provider, env_lookup) {
        Ok(a) => a,
        Err(e) => {
            return emit_subagent_frame(SubagentResultFrame {
                ok: false,
                result: None,
                error: Some(e),
                usage: None,
            });
        }
    };
    let protocol = parse_protocol_str(&task.protocol)
        .unwrap_or_else(|| provider_protocol(provider, &task.model, None));
    let session_id = env::var("SELT_CORE_SESSION_ID")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
    let cache_key = cache_identity_for(
        &cache_session_seed(Some(&session_id)),
        CacheRole::Main,
        provider,
        protocol,
        &auth.base_url,
    )
    .map(|id| id.key);
    let trace_secrets = collect_subagent_trace_secrets(&auth.token);
    let headers = provider_headers(
        provider,
        &auth.token,
        &HeaderOptions {
            env_name: auth.env_name.clone(),
            account_id: auth.account_id.clone(),
            session_id: cache_key.clone(),
            protocol: Some(protocol),
            codex_turn_state: None,
        },
    );
    let client = UreqProviderClient::new(provider, auth.base_url, headers).with_auth_refresh(
        store,
        auth.env_name,
        cache_key,
        protocol,
        auth.account_id,
        auth.expires_at,
    );
    let (user_agents_path, user_skill_dir) = default_user_paths();
    let explicit_bundle = session_bundle_dir_from_env();
    let is_temp_bundle = explicit_bundle.is_none();
    let bundle_dir = explicit_bundle
        .unwrap_or_else(|| env::temp_dir().join(format!("selt-agent-sub-{session_id}")));
    let agent_home_dir = default_auth_path().and_then(|p| p.parent().map(Path::to_path_buf));
    let events_dir = env::var_os("SELT_EVENTS_DIR")
        .filter(|s| !s.is_empty())
        .map(PathBuf::from);
    let parsed_mode =
        parse_permission_mode(&task.permission_mode).unwrap_or(AgentPermissionMode::Ask);
    let perm_mode = resolve_subagent_permission_mode(
        parsed_mode,
        env::var("SELT_CORE_APPROVE").ok().as_deref(),
    );
    let effort = EffortLevel::parse(&task.effort).unwrap_or(EffortLevel::Off);

    let cancel = Arc::new(AtomicBool::new(false));
    let approve_bash: Option<selt_agent::tools::BashApprovalHook> = events_dir.clone().map(|dir| {
        let parent_tid = task.parent_terminal_id.clone();
        let run_id = task.run_id.clone();
        let cancel_ref = Arc::clone(&cancel);
        let req_seq = std::sync::atomic::AtomicU64::new(0);
        let child_sidecar = SidecarWriter::new(
            Some(dir.clone()),
            env::var("SELT_TERMINAL_ID").ok().filter(|s| !s.is_empty()),
            1,
        );
        Arc::new(move |command: &str, reason: &str| -> bool {
            let n = req_seq.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
            let req_id = format!("sub-{}-{n}", std::process::id());
            let created_at = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_millis() as u64)
                .unwrap_or(0);
            let req = selt_shared::subagent_approval::SubagentApprovalRequest {
                request_id: req_id.clone(),
                parent_terminal_id: parent_tid.clone(),
                run_id: run_id.clone(),
                command: command.to_string(),
                reason: reason.to_string(),
                created_at,
            };
            if selt_shared::subagent_approval::write_approval_request(&dir, &req).is_err() {
                return false;
            }
            child_sidecar.emit_intervention_requested(
                &req_id,
                &format!("Subagent {run_id}: {command}"),
                &["Approve", "Deny"],
                true,
            );
            let timeout_ms = env::var("SELT_SUBAGENT_APPROVAL_TIMEOUT_MS")
                .ok()
                .and_then(|v| v.parse::<u64>().ok())
                .unwrap_or(60_000);
            let approved = selt_shared::subagent_approval::poll_approval_response(
                &dir,
                &parent_tid,
                &run_id,
                &req_id,
                std::time::Duration::from_millis(timeout_ms),
                &cancel_ref,
            )
            .unwrap_or(false);
            child_sidecar.emit_intervention_resolved(&req_id);
            approved
        }) as selt_agent::tools::BashApprovalHook
    });

    let catalog_hints = selt_agent::catalog::CatalogRouteHints {
        protocol_override: Some(protocol),
        ..Default::default()
    };
    let mut engine = AgentEngine::new_with_memory(
        AgentConfig {
            provider,
            model: task.model.clone(),
            cwd: PathBuf::from(&task.cwd),
            user_agents_path,
            user_skill_dir,
            session_id,
            session_bundle: SessionBundle::new(&bundle_dir),
            sidecar: SidecarWriter::new(
                events_dir.clone(),
                env::var("SELT_TERMINAL_ID").ok().filter(|s| !s.is_empty()),
                1,
            ),
            effort,
            max_tokens: default_max_tokens(effort),
            context_window: None,
            catalog_hints,
            permission_mode: perm_mode,
            permission_rules: selt_agent::tui::load_project_permission_rules(Path::new(&task.cwd)),
            plan_mode: false,
            read_only: task.read_only,
            worldline_candidate: env::var("SELT_WORLDLINE_CANDIDATE").as_deref() == Ok("1"),
            mcp_config_path: agent_home_dir.as_ref().map(|d| d.join("mcp.json")),
            mcp_auth_path: agent_home_dir.as_ref().map(|d| d.join("mcp-auth.json")),
            allow_loopback_mcp: allow_loopback_mcp(),
            subagent: SubagentRuntimeConfig {
                depth: task.depth,
                events_dir: events_dir.clone(),
                terminal_id: Some(task.parent_terminal_id.clone()),
                active_run_id: Some(task.run_id.clone()),
                admission_timeout_ms: None,
                fan_in_timeout_ms: None,
            },
            approve_bash,
            cancel,
        },
        client,
        selt_agent::prefs::default_memory_root(),
        selt_agent::prefs::resolve_project_key_for_cwd(Path::new(&task.cwd), false),
    )
    .with_preferences_path(selt_agent::prefs::default_preferences_path());
    if let Some(cat) = selt_agent::rates::load_default_cached_rate_catalog() {
        engine.set_rate_catalog(Arc::new(cat));
    }
    if env::var("SELT_CORE_RESUME").as_deref() == Ok("1") {
        let _ = engine.replay_existing();
    }

    let role_line = if task.read_only {
        "Read-only research subagent: edits, bash, and network mutations are disabled."
    } else {
        "Background subagent for an independent subtask."
    };
    let child_prompt = format!(
        "[Subagent {}: {role_line} Parent messages arrive as \"Parent message (seq N): ...\" user turns — follow redirections, answer questions in your result.]\n\n{}",
        task.run_id, task.brief
    );

    let trace_events_dir = events_dir.clone();
    let trace_parent_tid = task.parent_terminal_id.clone();
    let trace_run_id = task.run_id.clone();
    let mut pending_assistant_trace = String::new();
    let outcome = engine.run_prompt(&child_prompt, None, &mut |ev| match ev {
        EngineEvent::TextDelta(t) => {
            let safe_t = scrub_trace_secrets(&t, &trace_secrets);
            let _ = selt_shared::print_stdout_safe(&safe_t);
            if pending_assistant_trace.len() < 4_096 {
                pending_assistant_trace.push_str(&t);
            }
        }
        EngineEvent::ToolStart { .. } => {
            if let Some(ref dir) = trace_events_dir
                && !pending_assistant_trace.trim().is_empty()
            {
                let safe = scrub_trace_secrets(&pending_assistant_trace, &trace_secrets);
                selt_shared::subagent_wire::append_subagent_trace_event(
                    dir,
                    &trace_parent_tid,
                    &trace_run_id,
                    "assistant",
                    None,
                    &safe,
                    None,
                );
            }
            pending_assistant_trace.clear();
        }
        EngineEvent::ToolEnd {
            name, ok, output, ..
        } => {
            if let Some(ref dir) = trace_events_dir {
                if !pending_assistant_trace.trim().is_empty() {
                    let safe = scrub_trace_secrets(&pending_assistant_trace, &trace_secrets);
                    selt_shared::subagent_wire::append_subagent_trace_event(
                        dir,
                        &trace_parent_tid,
                        &trace_run_id,
                        "assistant",
                        None,
                        &safe,
                        None,
                    );
                    pending_assistant_trace.clear();
                }
                if !output.trim().is_empty() {
                    let safe_out = scrub_trace_secrets(&output, &trace_secrets);
                    selt_shared::subagent_wire::append_subagent_trace_event(
                        dir,
                        &trace_parent_tid,
                        &trace_run_id,
                        "tool_output",
                        Some(&name),
                        &safe_out,
                        Some(ok),
                    );
                }
            }
        }
        _ => {}
    });
    if let Some(ref dir) = trace_events_dir
        && !pending_assistant_trace.trim().is_empty()
    {
        let safe = scrub_trace_secrets(&pending_assistant_trace, &trace_secrets);
        selt_shared::subagent_wire::append_subagent_trace_event(
            dir,
            &trace_parent_tid,
            &trace_run_id,
            "assistant",
            None,
            &safe,
            None,
        );
    }
    let child_usage = engine.tab_usage_totals();
    let usage = (!child_usage.is_empty()).then_some(child_usage);
    if is_temp_bundle {
        let _ = std::fs::remove_dir_all(&bundle_dir);
    }

    match outcome {
        Ok(sum) if sum.status == "success" => {
            let scrubbed = scrub_trace_secrets(&sum.final_text, &trace_secrets);
            emit_subagent_frame(SubagentResultFrame {
                ok: true,
                result: Some(truncate_utf8(&scrubbed, MAX_SUBAGENT_RESULT_CHARS)),
                error: None,
                usage,
            })
        }
        Ok(sum) => emit_subagent_frame(SubagentResultFrame {
            ok: false,
            result: None,
            error: Some(scrub_trace_secrets(
                &format!("settled: {}", sum.status),
                &trace_secrets,
            )),
            usage,
        }),
        Err(err) => emit_subagent_frame(SubagentResultFrame {
            ok: false,
            result: None,
            error: Some(scrub_trace_secrets(&err, &trace_secrets)),
            usage,
        }),
    }
}

fn run_complete(args: &[String]) -> ExitCode {
    let mut prompt = args
        .iter()
        .position(|a| a == "--complete")
        .and_then(|pos| args.get(pos + 1))
        .filter(|s| !s.starts_with('-'))
        .cloned()
        .unwrap_or_default();
    if prompt.trim().is_empty() {
        use std::io::Read as _;
        let mut buf = String::new();
        let _ = std::io::stdin().take(64 * 1024).read_to_string(&mut buf);
        prompt = buf;
    }
    if prompt.trim().is_empty() {
        selt_shared::println_stderr_safe("error: --complete requires a prompt argument or stdin");
        return ExitCode::from(2);
    }
    let Some(auth_path) = default_auth_path() else {
        selt_shared::println_stderr_safe("error: HOME not set");
        return ExitCode::from(1);
    };
    let store = AuthStore::new(auth_path);
    let env_lookup = |k: &str| env::var(k).ok();
    let prefs = selt_agent::prefs::load_app_preferences_from(
        selt_agent::prefs::default_preferences_path().as_deref(),
    );
    let chosen = prefs
        .summary_model
        .as_deref()
        .and_then(selt_agent::prefs::parse_qualified_provider_model)
        .filter(|(prov, _)| {
            selt_agent::catalog::provider_has_credential(&store, *prov, &env_lookup)
        })
        .or_else(|| {
            prefs.recent_models.first().and_then(|recent| {
                let prov = ProviderId::from_id(&recent.provider)?;
                if selt_agent::catalog::provider_has_credential(&store, prov, &env_lookup)
                    && !recent.model.trim().is_empty()
                {
                    Some((prov, recent.model.trim().to_string()))
                } else {
                    None
                }
            })
        });
    let (provider, model) = match chosen {
        Some(pair) => pair,
        None => {
            let Some(provider) = store.first_authenticated_provider(env_lookup) else {
                selt_shared::println_stderr_safe("error: no authenticated provider");
                return ExitCode::from(1);
            };
            let def = provider_definition(provider);
            (provider, def.default_models.main.to_string())
        }
    };
    let protocol = provider_protocol(provider, &model, None);
    let session_id = format!("complete-{}", uuid::Uuid::new_v4());
    let (client, route_url, cache_identity) =
        match selt_agent::engine_runtime::build_summary_client(provider, protocol, &session_id) {
            Ok(parts) => parts,
            Err(msg) => {
                selt_shared::println_stderr_safe(&msg);
                return ExitCode::from(1);
            }
        };
    let supported = supported_effort_levels(provider, &model, protocol, None);
    let (effort, effort_control) = clamp_effort(EffortLevel::Off, &supported);
    let cache_flags =
        resolve_route_cache_flags(client.cache_gate(), provider, protocol, &route_url, &model);
    let msgs = [WireMessage {
        role: MessageRole::User,
        content: Value::String(prompt),
    }];
    let params = TurnRequestParams {
        provider,
        protocol,
        model: &model,
        system: "You are a concise assistant. Reply directly with the requested output.",
        messages: &msgs,
        tools: &[],
        max_tokens: 512,
        effort,
        effort_control,
        session_id: &session_id,
        include_anthropic_web_search: false,
        read_only: true,
        cache_identity: cache_identity.as_ref(),
        anthropic_cache_markers: cache_flags.anthropic_cache_markers,
        prompt_cache_key: cache_flags.prompt_cache_key,
        prompt_cache_options: cache_flags.prompt_cache_options,
        prompt_cache_breakpoints: cache_flags.prompt_cache_breakpoints,
    };
    let cancel = AtomicBool::new(false);
    match client.stream_turn(&params, &cancel, &mut |_| {}) {
        Ok(resp) => {
            let text = visible_assistant_text(&resp.blocks);
            let text = text.trim();
            let stream_interrupted =
                matches!(resp.stop_reason, StopReason::Other(ref s) if s == "stream_interrupted");
            if stream_interrupted || text.is_empty() {
                if stream_interrupted {
                    selt_shared::println_stderr_safe("error: completion stream interrupted");
                } else {
                    selt_shared::println_stderr_safe("error: completion returned empty output");
                }
                return ExitCode::from(1);
            }
            emit_stdout_line(text)
        }
        Err(err) => {
            selt_shared::println_stderr_safe(&format!("error: {err}"));
            ExitCode::from(1)
        }
    }
}

struct BackgroundJobReaper;

impl Drop for BackgroundJobReaper {
    fn drop(&mut self) {
        if selt_shared::tty::termination_signal_received() {
            selt_agent::tools::bash::reap_background_bash_jobs_for_exit();
        } else {
            selt_agent::tools::bash::reap_background_bash_jobs();
        }
    }
}

fn spawn_termination_reaper(grace_for_tui: bool) {
    if selt_shared::tty::install_termination_signal_handler().is_ok() {
        let _ = std::thread::Builder::new()
            .name("selt-sigterm-reaper".into())
            .spawn(move || {
                if selt_shared::tty::wait_for_termination_signal_blocking() {
                    selt_agent::tools::bash::reap_background_bash_jobs_for_exit();
                    if grace_for_tui {
                        // Normal TUI shutdown wakes immediately on `LoopEvent::Terminate`,
                        // restores ANSI/termios, cleans temp dirs, and returns from `main()`.
                        // Keep a hard-exit backstop inside the host's 450ms SIGKILL window.
                        std::thread::sleep(std::time::Duration::from_millis(220));
                    }
                    std::process::exit(143);
                }
            });
    }
}

fn main() -> ExitCode {
    selt_shared::crash_log::install_panic_hook("selt-agent", env!("CARGO_PKG_VERSION"));
    let _bg_reaper = BackgroundJobReaper;
    let args: Vec<String> = env::args().skip(1).collect();
    if args.first().map(String::as_str) == Some("--mcp-bridge") {
        let code = selt_agent::mcp::bridge::run_mcp_bridge();
        return ExitCode::from(code.clamp(0, 255) as u8);
    }
    if let Some(pos) = args.iter().position(|a| a == "--subagent-task") {
        spawn_termination_reaper(false);
        let path = args.get(pos + 1).map(String::as_str).unwrap_or("");
        return run_subagent_task(path);
    }
    if args.iter().any(|a| a == "--complete") {
        spawn_termination_reaper(false);
        return run_complete(&args);
    }
    if args.iter().any(|a| a == "-p" || a == "--print") {
        spawn_termination_reaper(false);
        return run_print_prompt(&args);
    }
    match args.first().map(String::as_str) {
        Some("--prefix-measure") => {
            let dir = args
                .get(1)
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from("."));
            run_prefix_measure(dir)
        }
        Some("--doctor") => {
            let dir = args
                .get(1)
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from("."));
            run_doctor(dir)
        }
        Some("--version" | "-V") => {
            emit_stdout_line(&format!("selt-agent {}", env!("CARGO_PKG_VERSION")))
        }
        Some("--help" | "-h") => print_help(),
        _ => {
            spawn_termination_reaper(true);
            run_interactive(&args)
        }
    }
}
