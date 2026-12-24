//! Observational hook script and per-CLI config installers.
//!
//! 1:1 port of `v0.1.80:electron/external-cli/{hook-config,hook-script,claude,codex,agy,grok,muse,prepare}.ts`.

use std::fs;
use std::path::{Path, PathBuf};

use selt_shared::durable_write::durable_atomic_write;
use serde_json::{Map, Value, json};

use super::ExternalCli;

pub const HOOK_SCRIPT_NAME: &str = "external-hook.mjs";

const CLAUDE_EVENTS: &[&str] = &[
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
];

const CODEX_EVENTS: &[&str] = &[
    "SessionStart",
    "SessionEnd",
    "UserPromptSubmit",
    "PreToolUse",
    "PermissionRequest",
    "PostToolUse",
    "Stop",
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
    "Stop",
    "SubagentStart",
    "SubagentStop",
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
    "SubagentStart",
    "SubagentStop",
    "Notification",
];

/// Environment variables Muse Code must forward into managed hook subprocesses.
/// Without `managed_hooks_env_vars`, Muse strips all `SELT_*` vars from hooks.
pub const MUSE_HOOK_ENV_VARS: &[&str] = &[
    "SELT_CLI_SOCK",
    "SELT_EXTERNAL_HOOK_SOCKET",
    "SELT_EXTERNAL_HOOK_TOKEN",
    "SELT_TERMINAL_ID",
    "SELT_TERMINAL_GENERATION",
];

const HOOK_SCRIPT: &str = r#"#!/usr/bin/env node
import { connect } from "node:net";

const HEAD = 32 * 1024;
const TAIL = 16 * 1024;

const SELT_CONTEXT =
  "You are running inside Selt desktop. Use the Selt MCP tools (if attached) or the `selt` CLI on PATH for this workspace:\n" +
  "- Web Preview: `selt preview <url|open|status|screenshot|snapshot|click|fill|type|press|wait|scroll|viewport|logs|handoff|close>` (`selt preview --help`).\n" +
  "- Plan Board, claims & delegation: `selt board read|post|delete|dispatch`, `selt board task add|claim|claim-next|wait|review|complete|dispatch`, `selt claims list|acquire|release`, `selt handoff`.\n" +
  "- Sessions & inbox: `selt sessions list|read|search|send|spawn|close`, `selt inbox [--peek]`, `selt open <path[:line]>`, `selt verify [--wait]`, `selt attention`.";

function extractEventName(text) {
  const hint = process.env.SELT_HOOK_EVENT || "";
  if (hint) return hint;
  const match = text
    .slice(0, 1024)
    .match(/"(?:hook_event_name|hookEventName|event_name|eventName)"\s*:\s*"([^"]+)"/);
  return match ? match[1] : "";
}

let finished = false;
function finish(detectedEvent = "") {
  if (finished) return;
  finished = true;
  const event = detectedEvent || process.env.SELT_HOOK_EVENT || "";
  const cli = hookCli();
  const hasCli = Boolean(process.env.SELT_CLI_SOCK);
  let body = "{}\n";
  if (cli === "gemini" && (event === "PreToolUse" || event === "Stop")) {
    body = '{"decision":"allow"}\n';
  } else if (hasCli && event === "SessionStart") {
    if (cli === "gemini") {
      body =
        JSON.stringify({
          injectSteps: [{ systemMessage: { systemMessage: SELT_CONTEXT } }],
        }) + "\n";
    } else if (cli === "claude" || cli === "codex" || cli === "muse" || cli === "grok") {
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
      head: input.subarray(0, HEAD).toString("utf8"),
      tail: input.subarray(input.length - TAIL).toString("utf8"),
    };
  }
  if (cli) wire.cli = cli;
  if (!socketPath || !token || !terminalId || !Number.isInteger(generation)) {
    finish(detectedEvent);
  } else {
    const body = JSON.stringify(wire);
    const sock = connect(socketPath);
    let sent = false;
    const done = () => {
      if (sent) return;
      sent = true;
      sock.destroy();
      finish(detectedEvent);
    };
    sock.setTimeout(1000);
    sock.on("timeout", done);
    sock.on("error", done);
    sock.on("connect", () => sock.end(body));
    sock.on("close", done);
  }
} catch {
  finish(detectedEvent);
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

pub fn write_hook_script(path: &Path) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("create hook dir: {e}"))?;
    }
    durable_atomic_write(path, HOOK_SCRIPT.as_bytes())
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
    write_json(&managed, &hook_config(MUSE_EVENTS, command, 5))?;

    let existed = current.is_some();
    let mut settings = current.unwrap_or_default();
    let managed_str = managed.to_string_lossy().into_owned();
    let foreign = settings
        .get("managed_hooks_path")
        .and_then(Value::as_str)
        .is_some_and(|p| p != managed_str);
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

/// Install observational hooks for `cli` using `command` as the base hook runner.
pub fn prepare_external_cli(cli: ExternalCli, command: &str, home: &Path) -> Result<(), String> {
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

        install_codex_hooks(&home.join(".codex"), &cmd).unwrap();
        assert!(home.join(".codex/hooks.json").is_file());
        install_agy_hooks(&home.join(".gemini"), &cmd).unwrap();
        let agy_hooks: Value = serde_json::from_str(
            &fs::read_to_string(home.join(".gemini/config/hooks.json")).unwrap(),
        )
        .unwrap();
        assert!(agy_hooks["selt-observe"]["SessionStart"].is_array());
        assert!(agy_hooks["selt-observe"]["PreInvocation"].is_array());
        install_grok_hooks(&home.join(".grok"), &cmd).unwrap();
        assert!(home.join(".grok/hooks/selt.json").is_file());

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
        assert!(muse_dir.join("selt-hooks.json").is_file());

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
}
