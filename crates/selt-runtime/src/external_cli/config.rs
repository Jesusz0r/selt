//! Observational hook script and per-CLI config installers.
//!
//! 1:1 port of `v0.1.80:electron/external-cli/{hook-config,hook-script,claude,codex,agy,grok,muse,prepare}.ts`.

use std::fs;
use std::path::{Path, PathBuf};

use selt_shared::durable_write::durable_atomic_write;
use selt_shared::external_tools::{MANAGED_SKILLS, ManagedSkillSpec};
use serde_json::{Map, Value, json};

use super::ExternalCli;

pub const HOOK_SCRIPT_NAME: &str = "external-hook.mjs";

const CLAUDE_EVENTS: &[&str] = &[
    "SessionStart",
    "SessionEnd",
    "UserPromptSubmit",
    "PreToolUse",
    "PermissionRequest",
    "PermissionDenied",
    "PostToolUse",
    "PostToolUseFailure",
    "Stop",
    "StopFailure",
    "Interrupt",
    "Elicitation",
    "ElicitationResult",
    "SubagentStart",
    "SubagentStop",
    "Notification",
];

const CODEX_EVENTS: &[&str] = &[
    "SessionStart",
    "SessionEnd",
    "UserPromptSubmit",
    "PreToolUse",
    "PermissionRequest",
    "PostToolUse",
    "Stop",
    "Interrupt",
    "SubagentStart",
    "SubagentStop",
];

const GROK_EVENTS: &[&str] = &[
    "SessionStart",
    "SessionEnd",
    "UserPromptSubmit",
    "PreToolUse",
    "PostToolUse",
    "PostToolUseFailure",
    "PermissionDenied",
    "Stop",
    "StopFailure",
    "SubagentStart",
    "SubagentStop",
    "Notification",
];

const MUSE_EVENTS: &[&str] = &[
    "SessionStart",
    "SessionEnd",
    "UserPromptSubmit",
    "PreToolUse",
    "PermissionRequest",
    "PostToolUse",
    "PostToolUseFailure",
    "Stop",
    "StopFailure",
    "SubagentStart",
    "SubagentStop",
    "Notification",
];

/// Environment variables Muse Code must forward into managed hook subprocesses.
/// Without `managed_hooks_env_vars`, Muse strips all `SELT_*` vars from hooks.
pub const MUSE_HOOK_ENV_VARS: &[&str] = &[
    "SELT_CLI_SOCK",
    "SELT_EXTERNAL_CLI",
    "SELT_EXTERNAL_HOOK_SOCKET",
    "SELT_EXTERNAL_HOOK_TOKEN",
    "SELT_TERMINAL_ID",
    "SELT_TERMINAL_GENERATION",
];

const HOOK_SCRIPT: &str = r#"#!/usr/bin/env node
import { connect } from "node:net";

const HEAD = 32 * 1024;
const TAIL = 16 * 1024;
const MAX_REPLY_BYTES = 128 * 1024;

const SELT_CONTEXT = __SELT_CONTEXT_JSON__;

function extractEventName(text) {
  const hint = process.env.SELT_HOOK_EVENT || "";
  if (hint) return hint;
  const match = text
    .slice(0, 1024)
    .match(/"(?:hook_event_name|hookEventName|event_name|eventName)"\s*:\s*"([^"]+)"/);
  return match ? match[1] : "";
}

function parseServerReply(rawReply) {
  if (!rawReply) return null;
  try {
    const parsed = JSON.parse(rawReply);
    if (
      parsed &&
      parsed.preToolUseDecision === "deny" &&
      typeof parsed.preToolUseReason === "string" &&
      parsed.preToolUseReason.length > 0
    ) {
      return { preToolUseDecision: "deny", reason: parsed.preToolUseReason };
    }
    if (
      parsed &&
      typeof parsed.inboxPrompt === "string" &&
      parsed.inboxPrompt.length > 0 &&
      typeof parsed.inboxMode === "string"
    ) {
      return { mode: parsed.inboxMode, prompt: parsed.inboxPrompt };
    }
  } catch {}
  return null;
}

let finished = false;
function finish(detectedEvent = "", reply = null) {
  if (finished) return;
  finished = true;
  const event = detectedEvent || process.env.SELT_HOOK_EVENT || "";
  const cli = hookCli();
  const hasCli = Boolean(process.env.SELT_CLI_SOCK);
  const isClaudeLike =
    cli === "claude" || cli === "codex" || cli === "muse" || cli === "grok";
  let body = "{}\n";
  if (reply && reply.preToolUseDecision === "deny" && reply.reason) {
    if (cli === "gemini") {
      body = JSON.stringify({ decision: "deny", reason: reply.reason }) + "\n";
    } else {
      body =
        JSON.stringify({
          hookSpecificOutput: {
            hookEventName: "PreToolUse",
            permissionDecision: "deny",
            permissionDecisionReason: reply.reason,
          },
        }) + "\n";
    }
  } else if (reply && reply.prompt) {
    if (reply.mode === "post_tool_use" && isClaudeLike) {
      body =
        JSON.stringify({
          hookSpecificOutput: {
            hookEventName: "PostToolUse",
            additionalContext: reply.prompt,
          },
        }) + "\n";
    } else if (reply.mode === "pre_invocation" && cli === "gemini") {
      body =
        JSON.stringify({
          injectSteps: [{ systemMessage: { systemMessage: reply.prompt } }],
        }) + "\n";
    } else if (reply.mode === "stop") {
      if (cli === "gemini") {
        body = JSON.stringify({ decision: "continue", reason: reply.prompt }) + "\n";
      } else if (isClaudeLike) {
        body = JSON.stringify({ decision: "block", reason: reply.prompt }) + "\n";
      }
    }
  } else if (cli === "gemini" && (event === "PreToolUse" || event === "Stop")) {
    body = '{"decision":"allow"}\n';
  } else if (hasCli && event === "SessionStart") {
    if (cli === "gemini") {
      body =
        JSON.stringify({
          injectSteps: [{ systemMessage: { systemMessage: SELT_CONTEXT } }],
        }) + "\n";
    } else if (isClaudeLike) {
      body =
        JSON.stringify({
          hookSpecificOutput: {
            hookEventName: "SessionStart",
            additionalContext: SELT_CONTEXT,
          },
        }) + "\n";
    }
  }
  process.stdout.write(body, () => process.exit(0));
}

function stampEvent(text) {
  const hint = process.env.SELT_HOOK_EVENT || "";
  if (!hint) return text;
  const at = text.indexOf("{");
  if (at < 0 || text.slice(0, at).trim() !== "") return text;
  const nearStart = text.slice(at, at + 400);
  if (/"(?:hook_event_name|hookEventName|event_name|eventName)"/.test(nearStart)) return text;
  return text.slice(0, at + 1) + '"hook_event_name":' + JSON.stringify(hint) + "," + text.slice(at + 1);
}

function sliceUtf8Prefix(buf, maxBytes) {
  let end = Math.min(buf.length, maxBytes);
  while (end > 0 && (buf[end] & 0xc0) === 0x80) end--;
  return buf.subarray(0, end).toString("utf8");
}

function sliceUtf8Suffix(buf, maxBytes) {
  let start = Math.max(0, buf.length - maxBytes);
  while (start < buf.length && (buf[start] & 0xc0) === 0x80) start++;
  return buf.subarray(start).toString("utf8");
}

function hookCli() {
  const named = process.env.SELT_EXTERNAL_CLI || "";
  if (named) return named;
  // Installed agy hooks set only the event. That prefix is agy's.
  return process.env.SELT_HOOK_EVENT ? "gemini" : "";
}

let detectedEvent = "";
try {
  const socketPath = process.env.SELT_EXTERNAL_HOOK_SOCKET ?? "";
  const token = process.env.SELT_EXTERNAL_HOOK_TOKEN ?? "";
  const terminalId = process.env.SELT_TERMINAL_ID ?? "";
  const generation = Number(process.env.SELT_TERMINAL_GENERATION);
  const chunks = [];
  for await (const chunk of process.stdin) chunks.push(chunk);
  const rawText = Buffer.concat(chunks).toString("utf8");
  detectedEvent = extractEventName(rawText);
  const input = Buffer.from(stampEvent(rawText));
  const cli = hookCli();
  let wire;
  if (input.length <= HEAD) {
    wire = { v: 1, token, terminalId, generation, payload: input.toString("utf8") };
  } else {
    wire = {
      v: 1, token, terminalId, generation,
      head: sliceUtf8Prefix(input, HEAD),
      tail: sliceUtf8Suffix(input, TAIL),
    };
  }
  if (cli) wire.cli = cli;
  if (!socketPath || !token || !terminalId || !Number.isInteger(generation)) {
    finish(detectedEvent, null);
  } else {
    const body = JSON.stringify(wire);
    const sock = connect(socketPath);
    const replyChunks = [];
    let replyBytes = 0;
    let replyOverflow = false;
    let sent = false;
    const done = () => {
      if (sent) return;
      sent = true;
      sock.destroy();
      const rawReply =
        !replyOverflow && replyChunks.length > 0
          ? Buffer.concat(replyChunks).toString("utf8").trim()
          : "";
      finish(detectedEvent, parseServerReply(rawReply));
    };
    sock.setTimeout(1500);
    sock.on("data", (chunk) => {
      if (replyOverflow) return;
      replyBytes += chunk.length;
      if (replyBytes > MAX_REPLY_BYTES) {
        replyOverflow = true;
        replyChunks.length = 0;
        done();
        return;
      }
      replyChunks.push(chunk);
    });
    sock.on("timeout", done);
    sock.on("error", done);
    sock.on("connect", () => sock.end(body));
    sock.on("close", done);
  }
} catch {
  finish(detectedEvent, null);
}
"#;

pub fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

pub fn hook_command(node_path: &str, script_path: &Path) -> String {
    format!(
        "{} {}",
        shell_quote(node_path),
        shell_quote(&script_path.to_string_lossy())
    )
}

pub fn external_cli_hook_command(cli: ExternalCli, command: &str) -> String {
    format!("SELT_EXTERNAL_CLI={} {command}", cli.id())
}

pub fn render_hook_script() -> String {
    let context_json = serde_json::to_string(&selt_shared::external_tools::hook_session_context())
        .unwrap_or_else(|_| "\"\"".to_string());
    HOOK_SCRIPT.replace("__SELT_CONTEXT_JSON__", &context_json)
}

pub fn write_hook_script(path: &Path) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("create hook dir: {e}"))?;
    }
    let rendered = render_hook_script();
    durable_atomic_write(path, rendered.as_bytes())
        .map_err(|e| format!("write hook script: {e}"))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o755))
            .map_err(|e| format!("chmod hook script: {e}"))?;
    }
    Ok(())
}

pub fn resolve_hook_node(cli_bin: &Path) -> Option<String> {
    if let Some(parent) = cli_bin.parent() {
        let sibling = parent.join("node");
        if sibling.is_file() {
            return Some(sibling.to_string_lossy().into_owned());
        }
    }
    let path_var = crate::terminal::resolved_path_env()?;
    for dir in std::env::split_paths(&path_var) {
        let candidate = dir.join("node");
        if candidate.is_file() {
            return Some(candidate.to_string_lossy().into_owned());
        }
    }
    None
}

fn command_group(command: &str, timeout: u64) -> Value {
    json!({
        "hooks": [{
            "type": "command",
            "command": command,
            "timeout": timeout,
        }]
    })
}

pub fn hook_config(events: &[&str], command: &str, timeout: u64) -> Value {
    let mut hooks = Map::new();
    for &event in events {
        hooks.insert(event.to_string(), json!([command_group(command, timeout)]));
    }
    json!({ "hooks": hooks })
}

fn strip_selt_hooks(existing: Option<&Value>) -> Map<String, Value> {
    let mut hooks = Map::new();
    if let Some(obj) = existing.and_then(Value::as_object) {
        for (event, groups) in obj {
            let Some(arr) = groups.as_array() else {
                hooks.insert(event.clone(), groups.clone());
                continue;
            };
            let kept: Vec<Value> = arr
                .iter()
                .filter(|g| !g.to_string().contains(HOOK_SCRIPT_NAME))
                .cloned()
                .collect();
            if !kept.is_empty() {
                hooks.insert(event.clone(), Value::Array(kept));
            }
        }
    }
    hooks
}

pub fn merge_hook_events(
    existing: Option<&Value>,
    events: &[&str],
    command: &str,
    timeout: u64,
) -> Value {
    let mut hooks = strip_selt_hooks(existing);
    for &event in events {
        let mut arr = hooks
            .get(event)
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        arr.push(command_group(command, timeout));
        hooks.insert(event.to_string(), Value::Array(arr));
    }
    Value::Object(hooks)
}

fn read_json_object(path: &Path, invalid_msg: &str) -> Result<Option<Map<String, Value>>, String> {
    match fs::read_to_string(path) {
        Ok(raw) => {
            let parsed: Value = serde_json::from_str(&raw).map_err(|_| invalid_msg.to_string())?;
            parsed
                .as_object()
                .cloned()
                .map(Some)
                .ok_or_else(|| invalid_msg.to_string())
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err.to_string()),
    }
}

fn write_json(path: &Path, value: &Value) -> Result<(), String> {
    let mut next = serde_json::to_string_pretty(value).map_err(|e| e.to_string())?;
    next.push('\n');
    if let Ok(prev) = fs::read_to_string(path)
        && prev == next
    {
        return Ok(());
    }
    durable_atomic_write(path, next.as_bytes()).map_err(|e| format!("write hook json: {e}"))
}

pub fn install_claude_settings(dir: &Path, command: &str) -> Result<(), String> {
    let path = dir.join("settings.json");
    let mut current =
        read_json_object(&path, "claude settings are not a JSON object")?.unwrap_or_default();
    fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    let merged = merge_hook_events(current.get("hooks"), CLAUDE_EVENTS, command, 5);
    current.insert("hooks".into(), merged);
    write_json(&path, &Value::Object(current))
}

pub fn install_codex_hooks(codex_home: &Path, command: &str) -> Result<(), String> {
    fs::create_dir_all(codex_home).map_err(|e| e.to_string())?;
    let path = codex_home.join("hooks.json");
    let mut current =
        read_json_object(&path, "codex hooks are not a JSON object")?.unwrap_or_default();
    let merged = merge_hook_events(current.get("hooks"), CODEX_EVENTS, command, 5);
    current.insert("hooks".into(), merged);
    write_json(&path, &Value::Object(current))?;
    let _ = fs::remove_file(codex_home.join("selt.config.toml"));
    Ok(())
}

pub fn install_agy_hooks(gemini_home: &Path, command: &str) -> Result<(), String> {
    let dir = gemini_home.join("config");
    let path = dir.join("hooks.json");
    let mut current =
        read_json_object(&path, "agy hooks are not a JSON object")?.unwrap_or_default();
    fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let mut hook = Map::new();
    for event in ["SessionStart", "PreInvocation", "Stop"] {
        let cmd = format!("SELT_HOOK_EVENT={event} {command}");
        hook.insert(
            event.into(),
            json!([{ "type": "command", "command": cmd, "timeout": 5 }]),
        );
    }
    for event in ["PreToolUse", "PostToolUse"] {
        let cmd = format!("SELT_HOOK_EVENT={event} {command}");
        hook.insert(
            event.into(),
            json!([{
                "matcher": "*",
                "hooks": [{ "type": "command", "command": cmd, "timeout": 5 }],
            }]),
        );
    }
    current.insert("selt-observe".into(), Value::Object(hook));
    write_json(&path, &Value::Object(current))
}

pub fn install_grok_hooks(grok_home: &Path, command: &str) -> Result<(), String> {
    let dir = grok_home.join("hooks");
    fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    write_json(
        &dir.join("selt.json"),
        &hook_config(GROK_EVENTS, command, 5),
    )
}

fn has_mcp_server_in_file(path: &Path, name: &str) -> bool {
    let Ok(raw) = fs::read_to_string(path) else {
        return false;
    };
    let Ok(parsed) = serde_json::from_str::<Value>(&raw) else {
        return false;
    };
    parsed
        .get("mcpServers")
        .and_then(Value::as_object)
        .is_some_and(|m| m.get(name).is_some_and(|v| !v.is_null()))
}

pub fn muse_config_dir(home: &Path) -> PathBuf {
    let cfg_root = env_dir("XDG_CONFIG_HOME").unwrap_or_else(|| home.join(".config"));
    cfg_root.join("muse")
}

pub fn muse_managed_hooks_path(home: &Path) -> PathBuf {
    muse_config_dir(home).join("selt-hooks.json")
}

/// Returns true if `name` is already configured under `mcpServers` in Muse's user
/// `settings.json` or an enclosing project `.mcp.json`. Muse rejects `-c mcpServers.<name>`
/// with `"the server name is reserved"` when a lower-precedence source already defines it.
pub fn muse_mcp_server_defined(config_dir: &Path, cwd: &Path, name: &str) -> bool {
    if has_mcp_server_in_file(&config_dir.join("settings.json"), name) {
        return true;
    }
    for dir in cwd.ancestors().take(16) {
        if has_mcp_server_in_file(&dir.join(".mcp.json"), name) {
            return true;
        }
        if dir.join(".git").exists() {
            break;
        }
    }
    false
}

pub fn install_muse_hooks(config_dir: &Path, command: &str) -> Result<(), String> {
    let managed = config_dir.join("selt-hooks.json");
    let settings_path = config_dir.join("settings.json");
    let current = read_json_object(&settings_path, "muse settings are not a JSON object")?;
    fs::create_dir_all(config_dir).map_err(|e| e.to_string())?;
    let mut muse_cfg = hook_config(MUSE_EVENTS, command, 5);
    // Muse requires `async: true` on `Interrupt` and `ToolUseStart` hooks;
    // synchronous handlers for these events are rejected with `UnsupportedHandler`.
    if let Some(hooks) = muse_cfg.get_mut("hooks").and_then(Value::as_object_mut) {
        for event in ["Interrupt", "ToolUseStart"] {
            hooks.insert(
                event.into(),
                json!([{
                    "hooks": [{
                        "type": "command",
                        "command": command,
                        "timeout": 5,
                        "async": true,
                    }]
                }]),
            );
        }
    }
    write_json(&managed, &muse_cfg)?;

    let existed = current.is_some();
    let mut settings = current.unwrap_or_default();
    let managed_str = managed.to_string_lossy().into_owned();
    let legacy_termina = config_dir
        .join("termina-hooks.json")
        .to_string_lossy()
        .into_owned();
    let foreign = settings
        .get("managed_hooks_path")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|p| !p.is_empty())
        .is_some_and(|p| p != managed_str && p != legacy_termina);
    // Muse strips SELT_* env vars from `settings.json["hooks"]`; remove any legacy
    // Selt entries there so hooks run via `managed_hooks_path` + `managed_hooks_env_vars`
    // (on disk when non-foreign, and via per-launch `-c` flags from Selt).
    if settings.contains_key("hooks") {
        let cleaned = strip_selt_hooks(settings.get("hooks"));
        if cleaned.is_empty() {
            settings.remove("hooks");
        } else {
            settings.insert("hooks".into(), Value::Object(cleaned));
        }
    }
    if !foreign {
        settings.insert("managed_hooks_path".into(), Value::String(managed_str));
        let mut env_vars: Vec<String> = settings
            .get("managed_hooks_env_vars")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .map(ToString::to_string)
                    .collect()
            })
            .unwrap_or_default();
        for &var in MUSE_HOOK_ENV_VARS {
            if !env_vars.iter().any(|v| v == var) {
                env_vars.push(var.to_string());
            }
        }
        settings.insert("managed_hooks_env_vars".into(), json!(env_vars));
        if !existed {
            settings.insert("schema_version".into(), json!(1));
        }
    }
    write_json(&settings_path, &Value::Object(settings))
}

fn env_dir(name: &str) -> Option<PathBuf> {
    let val = std::env::var_os(name)?;
    let s = val.to_string_lossy();
    let trimmed = s.trim();
    if trimmed.is_empty() || trimmed.contains('\0') {
        return None;
    }
    let p = PathBuf::from(trimmed);
    p.is_absolute().then_some(p)
}

/// Outcome of syncing one Selt-managed `SKILL.md` into a skills directory.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SkillSyncStatus {
    Written,
    UpToDate,
    PreservedUserFile,
}

impl SkillSyncStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Written => "written",
            Self::UpToDate => "up-to-date",
            Self::PreservedUserFile => "preserved user file",
        }
    }
}

/// Atomically install or refresh `<skills_root>/<spec.name>/SKILL.md` while respecting
/// user-customized files (lacking `spec.marker`) and refusing symlink targets.
pub fn sync_managed_skill_in_dir(
    skills_root: &Path,
    spec: &ManagedSkillSpec,
) -> Result<(PathBuf, SkillSyncStatus), String> {
    fs::create_dir_all(skills_root)
        .map_err(|e| format!("create skills dir {}: {e}", skills_root.display()))?;

    let skill_dir = skills_root.join(spec.name);
    match fs::symlink_metadata(&skill_dir) {
        Ok(meta) if meta.file_type().is_symlink() => {
            return Err(format!(
                "refusing to write managed skill through symlink {}",
                skill_dir.display()
            ));
        }
        Ok(meta) if !meta.is_dir() => {
            return Err(format!(
                "refusing to overwrite non-directory at {}",
                skill_dir.display()
            ));
        }
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            fs::create_dir_all(&skill_dir)
                .map_err(|err| format!("create skill dir {}: {err}", skill_dir.display()))?;
        }
        Err(e) => return Err(format!("stat {}: {e}", skill_dir.display())),
    }

    let skill_file = skill_dir.join("SKILL.md");
    let rendered = spec.render();
    match fs::symlink_metadata(&skill_file) {
        Ok(meta) if meta.file_type().is_symlink() => {
            return Err(format!(
                "refusing to overwrite symlinked skill file {}",
                skill_file.display()
            ));
        }
        Ok(meta) if !meta.is_file() => {
            return Err(format!(
                "refusing to overwrite non-file at {}",
                skill_file.display()
            ));
        }
        Ok(_) => {
            let existing = fs::read_to_string(&skill_file)
                .map_err(|e| format!("read {}: {e}", skill_file.display()))?;
            if !existing.contains(spec.marker) {
                return Ok((skill_file, SkillSyncStatus::PreservedUserFile));
            }
            if existing == rendered {
                return Ok((skill_file, SkillSyncStatus::UpToDate));
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(format!("stat {}: {e}", skill_file.display())),
    }

    durable_atomic_write(&skill_file, rendered.as_bytes())
        .map_err(|e| format!("write {}: {e}", skill_file.display()))?;
    Ok((skill_file, SkillSyncStatus::Written))
}

/// Sync all Selt-managed skills (`selt-tools`, `selt-browser-use`, `selt-computer-use`)
/// into one skills directory.
///
/// Fault-isolated per skill: a symlink or permission error on one skill never prevents
/// the remaining skills from being installed or refreshed.
pub fn sync_managed_skills_in_dir(
    skills_root: &Path,
) -> Vec<(PathBuf, Result<SkillSyncStatus, String>)> {
    let mut results = Vec::with_capacity(MANAGED_SKILLS.len());
    for spec in MANAGED_SKILLS {
        match sync_managed_skill_in_dir(skills_root, spec) {
            Ok((path, status)) => results.push((path, Ok(status))),
            Err(err) => results.push((skills_root.join(spec.name).join("SKILL.md"), Err(err))),
        }
    }
    results
}

/// Sync all Selt-managed skills for one external CLI under `home`.
///
/// Always refreshes `<home>/.agents/skills/` (universal Agent Skills location for
/// Selt Agent, Codex, Muse Code, Gemini/`agy`, OpenCode), and also refreshes
/// `<home>/.claude/skills/` for Claude Code.
pub fn sync_external_tools_skills_for_cli(
    cli: ExternalCli,
    home: &Path,
) -> Vec<(PathBuf, Result<SkillSyncStatus, String>)> {
    let mut results = sync_managed_skills_in_dir(&home.join(".agents").join("skills"));
    if cli == ExternalCli::Claude {
        results.extend(sync_managed_skills_in_dir(
            &home.join(".claude").join("skills"),
        ));
    }
    results
}

/// Sync all Selt-managed skills on desktop startup under `home`.
///
/// Always refreshes `<home>/.agents/skills/` (used by Selt Agent, Codex, Muse Code,
/// Gemini/`agy`, OpenCode), and refreshes `<home>/.claude/skills/` only when
/// `<home>/.claude` already exists (avoids creating `~/.claude` for non-Claude users).
pub fn sync_user_skills_on_startup(home: &Path) -> Vec<(PathBuf, Result<SkillSyncStatus, String>)> {
    let mut results = sync_managed_skills_in_dir(&home.join(".agents").join("skills"));
    let claude_home = home.join(".claude");
    if claude_home.is_dir() {
        results.extend(sync_managed_skills_in_dir(&claude_home.join("skills")));
    }
    results
}

/// Sync all Selt-managed skills into every supported user skill root under `home`.
pub fn sync_all_external_tools_skills(
    home: &Path,
) -> Vec<(PathBuf, Result<SkillSyncStatus, String>)> {
    let mut results = sync_managed_skills_in_dir(&home.join(".agents").join("skills"));
    results.extend(sync_managed_skills_in_dir(
        &home.join(".claude").join("skills"),
    ));
    results
}

/// Install observational hooks and refresh Selt-managed skills for `cli`.
pub fn prepare_external_cli(cli: ExternalCli, command: &str, home: &Path) -> Result<(), String> {
    // Best-effort skill sync: never block hook setup or CLI launch if a skill path is customized/read-only.
    let _ = sync_external_tools_skills_for_cli(cli, home);
    let prefixed = external_cli_hook_command(cli, command);
    match cli {
        ExternalCli::Codex => {
            let dir = env_dir("CODEX_HOME").unwrap_or_else(|| home.join(".codex"));
            install_codex_hooks(&dir, &prefixed)
        }
        ExternalCli::Claude => install_claude_settings(&home.join(".claude"), &prefixed),
        ExternalCli::Grok => {
            let dir = env_dir("GROK_HOME").unwrap_or_else(|| home.join(".grok"));
            install_grok_hooks(&dir, &prefixed)
        }
        ExternalCli::Gemini => install_agy_hooks(&home.join(".gemini"), &prefixed),
        ExternalCli::Muse => install_muse_hooks(&muse_config_dir(home), &prefixed),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use uuid::Uuid;

    #[test]
    fn installs_configs_idempotently_and_preserves_user_hooks() {
        let home = std::env::temp_dir().join(format!("selt-cli-cfg-{}", Uuid::new_v4()));
        let script = home.join(HOOK_SCRIPT_NAME);
        write_hook_script(&script).unwrap();
        assert!(script.is_file());

        let cmd = hook_command("/usr/bin/node", &script);
        let claude_dir = home.join(".claude");
        fs::create_dir_all(&claude_dir).unwrap();
        fs::write(
            claude_dir.join("settings.json"),
            r#"{"hooks":{"Stop":[{"hooks":[{"type":"command","command":"/bin/my-hook"}]}]}}"#,
        )
        .unwrap();
        install_claude_settings(
            &claude_dir,
            &external_cli_hook_command(ExternalCli::Claude, &cmd),
        )
        .unwrap();
        install_claude_settings(
            &claude_dir,
            &external_cli_hook_command(ExternalCli::Claude, &cmd),
        )
        .unwrap();
        let saved: Value =
            serde_json::from_str(&fs::read_to_string(claude_dir.join("settings.json")).unwrap())
                .unwrap();
        assert_eq!(saved["hooks"]["Stop"].as_array().unwrap().len(), 2);
        assert!(saved["hooks"]["Notification"].is_array());
        assert!(saved["hooks"]["PermissionDenied"].is_array());
        assert!(saved["hooks"]["Interrupt"].is_array());
        assert!(saved["hooks"]["Elicitation"].is_array());
        assert!(saved["hooks"]["ElicitationResult"].is_array());

        install_codex_hooks(&home.join(".codex"), &cmd).unwrap();
        let codex_hooks: Value =
            serde_json::from_str(&fs::read_to_string(home.join(".codex/hooks.json")).unwrap())
                .unwrap();
        assert!(codex_hooks["hooks"]["PostToolUse"].is_array());
        assert!(codex_hooks["hooks"]["Stop"].is_array());
        assert!(codex_hooks["hooks"]["Interrupt"].is_array());
        assert!(codex_hooks["hooks"].get("PostToolUseFailure").is_none());
        assert!(codex_hooks["hooks"].get("StopFailure").is_none());
        install_agy_hooks(&home.join(".gemini"), &cmd).unwrap();
        let agy_hooks: Value = serde_json::from_str(
            &fs::read_to_string(home.join(".gemini/config/hooks.json")).unwrap(),
        )
        .unwrap();
        assert!(agy_hooks["selt-observe"]["SessionStart"].is_array());
        assert!(agy_hooks["selt-observe"]["PreInvocation"].is_array());
        install_grok_hooks(&home.join(".grok"), &cmd).unwrap();
        let grok_hooks: Value =
            serde_json::from_str(&fs::read_to_string(home.join(".grok/hooks/selt.json")).unwrap())
                .unwrap();
        assert!(grok_hooks["hooks"]["StopFailure"].is_array());
        assert!(grok_hooks["hooks"]["Notification"].is_array());
        assert!(grok_hooks["hooks"]["PermissionDenied"].is_array());
        assert!(grok_hooks["hooks"].get("PermissionRequest").is_none());

        // Fresh Muse config sets managed_hooks_path + managed_hooks_env_vars and preserves custom vars.
        let fresh_muse = home.join("fresh-muse");
        fs::create_dir_all(&fresh_muse).unwrap();
        fs::write(
            fresh_muse.join("settings.json"),
            r#"{"managed_hooks_env_vars":["CUSTOM_VAR"]}"#,
        )
        .unwrap();
        install_muse_hooks(&fresh_muse, &cmd).unwrap();
        let fresh_settings: Value =
            serde_json::from_str(&fs::read_to_string(fresh_muse.join("settings.json")).unwrap())
                .unwrap();
        assert_eq!(
            fresh_settings["managed_hooks_path"],
            fresh_muse
                .join("selt-hooks.json")
                .to_string_lossy()
                .as_ref()
        );
        let env_vars = fresh_settings["managed_hooks_env_vars"].as_array().unwrap();
        assert!(env_vars.iter().any(|v| v == "CUSTOM_VAR"));
        for &required in MUSE_HOOK_ENV_VARS {
            assert!(
                env_vars.iter().any(|v| v == required),
                "missing {required} in managed_hooks_env_vars"
            );
        }

        // Foreign managed_hooks_path stays untouched while legacy Selt hooks are stripped
        // from settings.json["hooks"] and user hooks are preserved.
        let muse_dir = home.join(".config/muse");
        fs::create_dir_all(&muse_dir).unwrap();
        fs::write(
            muse_dir.join("settings.json"),
            format!(
                r#"{{"managed_hooks_path":"/custom/hooks.json","hooks":{{"Stop":[{{"hooks":[{{"type":"command","command":"/bin/my-hook"}}]}},{{"hooks":[{{"type":"command","command":"{}"}}]}}]}}}}"#,
                cmd.replace('\\', "\\\\").replace('"', "\\\"")
            ),
        )
        .unwrap();
        install_muse_hooks(&muse_dir, &cmd).unwrap();
        let muse_settings: Value =
            serde_json::from_str(&fs::read_to_string(muse_dir.join("settings.json")).unwrap())
                .unwrap();
        assert_eq!(muse_settings["managed_hooks_path"], "/custom/hooks.json");
        assert_eq!(muse_settings["hooks"]["Stop"].as_array().unwrap().len(), 1);
        let muse_hooks: Value =
            serde_json::from_str(&fs::read_to_string(muse_dir.join("selt-hooks.json")).unwrap())
                .unwrap();
        assert!(muse_hooks["hooks"]["StopFailure"].is_array());
        assert_eq!(
            muse_hooks["hooks"]["Interrupt"][0]["hooks"][0]["async"],
            Value::Bool(true)
        );
        assert_eq!(
            muse_hooks["hooks"]["ToolUseStart"][0]["hooks"][0]["async"],
            Value::Bool(true)
        );
        let rendered_hook = render_hook_script();
        assert!(!rendered_hook.contains("__SELT_CONTEXT_JSON__"));
        assert!(rendered_hook.contains("selt tools"));
        assert!(rendered_hook.contains("inboxMode"));
        assert!(rendered_hook.contains("preToolUseDecision"));
        assert!(rendered_hook.contains("permissionDecision"));
        assert!(rendered_hook.contains("permissionDecisionReason"));
        assert!(rendered_hook.contains("additionalContext"));
        assert!(rendered_hook.contains("injectSteps"));
        assert_eq!(fs::read_to_string(&script).unwrap(), rendered_hook);

        // Legacy `termina-hooks.json` managed_hooks_path migrates cleanly to `selt-hooks.json`.
        let legacy_muse = home.join("legacy-muse");
        fs::create_dir_all(&legacy_muse).unwrap();
        fs::write(
            legacy_muse.join("settings.json"),
            format!(
                r#"{{"managed_hooks_path":"{}"}}"#,
                legacy_muse
                    .join("termina-hooks.json")
                    .to_string_lossy()
                    .replace('\\', "\\\\")
                    .replace('"', "\\\"")
            ),
        )
        .unwrap();
        install_muse_hooks(&legacy_muse, &cmd).unwrap();
        let migrated_settings: Value =
            serde_json::from_str(&fs::read_to_string(legacy_muse.join("settings.json")).unwrap())
                .unwrap();
        assert_eq!(
            migrated_settings["managed_hooks_path"],
            legacy_muse
                .join("selt-hooks.json")
                .to_string_lossy()
                .as_ref()
        );
        assert!(
            migrated_settings["managed_hooks_env_vars"]
                .as_array()
                .unwrap()
                .iter()
                .any(|v| v == "SELT_EXTERNAL_HOOK_SOCKET")
        );

        // muse_mcp_server_defined detects user settings.json and project .mcp.json definitions.
        let proj = home.join("proj");
        fs::create_dir_all(proj.join("sub")).unwrap();
        assert!(!muse_mcp_server_defined(
            &muse_dir,
            &proj.join("sub"),
            "selt"
        ));
        fs::write(
            proj.join(".mcp.json"),
            r#"{"mcpServers":{"selt":{"command":"/bin/true"}}}"#,
        )
        .unwrap();
        assert!(muse_mcp_server_defined(
            &muse_dir,
            &proj.join("sub"),
            "selt"
        ));
        assert!(!muse_mcp_server_defined(
            &muse_dir,
            &proj.join("sub"),
            "other"
        ));

        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn managed_skill_sync_is_idempotent_refreshes_stale_and_preserves_user_edits() {
        let home = std::env::temp_dir().join(format!("selt-cli-skill-{}", Uuid::new_v4()));
        let agents_skills = home.join(".agents").join("skills");
        let claude_skills = home.join(".claude").join("skills");
        let n = MANAGED_SKILLS.len();
        assert_eq!(n, 3);
        let tools_spec = &MANAGED_SKILLS[0];

        // Muse syncs all 3 skills under ~/.agents/skills, without creating ~/.claude.
        let muse_res = sync_external_tools_skills_for_cli(ExternalCli::Muse, &home);
        assert_eq!(muse_res.len(), n);
        assert!(
            muse_res
                .iter()
                .all(|(_, s)| matches!(s, Ok(SkillSyncStatus::Written)))
        );
        for spec in MANAGED_SKILLS {
            assert!(agents_skills.join(spec.name).join("SKILL.md").is_file());
        }
        assert!(!claude_skills.exists());

        // Second run is a zero-write no-op.
        let (_, status2) = sync_managed_skill_in_dir(&agents_skills, tools_spec).unwrap();
        assert_eq!(status2, SkillSyncStatus::UpToDate);

        // Outdated managed file (still carries marker) gets refreshed.
        let agents_file = agents_skills.join(tools_spec.name).join("SKILL.md");
        fs::write(&agents_file, format!("old\n{}\n", tools_spec.marker)).unwrap();
        let (_, status3) = sync_managed_skill_in_dir(&agents_skills, tools_spec).unwrap();
        assert_eq!(status3, SkillSyncStatus::Written);
        assert_eq!(
            fs::read_to_string(&agents_file).unwrap(),
            tools_spec.render()
        );

        // User-customized file without the marker is preserved verbatim.
        let custom = "---\nname: selt-tools\n---\nMy custom instructions\n";
        fs::write(&agents_file, custom).unwrap();
        let (_, status4) = sync_managed_skill_in_dir(&agents_skills, tools_spec).unwrap();
        assert_eq!(status4, SkillSyncStatus::PreservedUserFile);
        assert_eq!(fs::read_to_string(&agents_file).unwrap(), custom);

        // Claude syncs both ~/.agents/skills (selt-tools preserved, others up-to-date)
        // and ~/.claude/skills (all 3 written).
        let claude_res = sync_external_tools_skills_for_cli(ExternalCli::Claude, &home);
        assert_eq!(claude_res.len(), n * 2);
        assert!(matches!(
            claude_res[0].1,
            Ok(SkillSyncStatus::PreservedUserFile)
        ));
        assert!(
            claude_res[n..]
                .iter()
                .all(|(_, s)| matches!(s, Ok(SkillSyncStatus::Written)))
        );
        for spec in MANAGED_SKILLS {
            assert!(claude_skills.join(spec.name).join("SKILL.md").is_file());
        }

        #[cfg(unix)]
        {
            let target = home.join("outside.md");
            fs::write(&target, "untouched").unwrap();
            let sym_root = home.join("sym-skills");
            let sym_dir = sym_root.join(tools_spec.name);
            fs::create_dir_all(&sym_dir).unwrap();
            std::os::unix::fs::symlink(&target, sym_dir.join("SKILL.md")).unwrap();
            // Fault isolation: symlink on skill 0 fails closed while skills 1.. still install!
            let iso_res = sync_managed_skills_in_dir(&sym_root);
            assert_eq!(iso_res.len(), n);
            assert!(iso_res[0].1.is_err());
            assert!(
                iso_res[1..]
                    .iter()
                    .all(|(_, s)| matches!(s, Ok(SkillSyncStatus::Written)))
            );
            assert_eq!(fs::read_to_string(&target).unwrap(), "untouched");

            let sym_dir_root = home.join("sym-dir-skills");
            fs::create_dir_all(&sym_dir_root).unwrap();
            std::os::unix::fs::symlink(&home, sym_dir_root.join(tools_spec.name)).unwrap();
            assert!(sync_managed_skill_in_dir(&sym_dir_root, tools_spec).is_err());
        }

        // Startup sync refreshes ~/.agents/skills without creating ~/.claude if absent,
        // and refreshes ~/.claude/skills once ~/.claude exists.
        let startup_home =
            std::env::temp_dir().join(format!("selt-cli-startup-{}", Uuid::new_v4()));
        let r1 = sync_user_skills_on_startup(&startup_home);
        assert_eq!(r1.len(), n);
        assert!(
            r1.iter()
                .all(|(_, s)| matches!(s, Ok(SkillSyncStatus::Written)))
        );
        assert!(!startup_home.join(".claude").exists());

        fs::create_dir_all(startup_home.join(".claude")).unwrap();
        let r2 = sync_user_skills_on_startup(&startup_home);
        assert_eq!(r2.len(), n * 2);
        assert!(
            r2[..n]
                .iter()
                .all(|(_, s)| matches!(s, Ok(SkillSyncStatus::UpToDate)))
        );
        assert!(
            r2[n..]
                .iter()
                .all(|(_, s)| matches!(s, Ok(SkillSyncStatus::Written)))
        );
        let _ = fs::remove_dir_all(&startup_home);

        let _ = fs::remove_dir_all(&home);
    }
}
