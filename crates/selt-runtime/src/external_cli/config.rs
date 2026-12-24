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

const HOOK_SCRIPT: &str = r#"#!/usr/bin/env node
import { connect } from "node:net";

const HEAD = 32 * 1024;
const TAIL = 16 * 1024;

const SELT_CONTEXT =
  "You are running inside Selt desktop. Use the Selt MCP tools (if attached) or the `selt` CLI on PATH for this workspace:\n" +
  "- Web Preview: `selt preview <url|open|status|screenshot|snapshot|click|fill|type|press|wait|scroll|viewport|logs|handoff|close>` (`selt preview --help`).\n" +
  "- Workspace & coordination: `selt board read|post`, `selt sessions list|read|search|send|close`, `selt handoff`, `selt open <path[:line]>`, `selt verify [--wait]`, `selt attention`.";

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
    } else if (cli === "codex") {
      body = JSON.stringify({ additionalContext: SELT_CONTEXT }) + "\n";
    } else if (cli === "claude" || cli === "muse" || cli === "grok") {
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

pub fn merge_hook_events(
    existing: Option<&Value>,
    events: &[&str],
    command: &str,
    timeout: u64,
) -> Value {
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
    if foreign {
        let merged = merge_hook_events(settings.get("hooks"), MUSE_EVENTS, command, 5);
        settings.insert("hooks".into(), merged);
    } else {
        settings.insert("managed_hooks_path".into(), Value::String(managed_str));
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
        ExternalCli::Muse => {
            let cfg_root = env_dir("XDG_CONFIG_HOME").unwrap_or_else(|| home.join(".config"));
            install_muse_hooks(&cfg_root.join("muse"), &prefixed)
        }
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

        let muse_dir = home.join(".config/muse");
        fs::create_dir_all(&muse_dir).unwrap();
        fs::write(
            muse_dir.join("settings.json"),
            r#"{"managed_hooks_path":"/custom/hooks.json"}"#,
        )
        .unwrap();
        install_muse_hooks(&muse_dir, &cmd).unwrap();
        let muse_settings: Value =
            serde_json::from_str(&fs::read_to_string(muse_dir.join("settings.json")).unwrap())
                .unwrap();
        assert_eq!(muse_settings["managed_hooks_path"], "/custom/hooks.json");
        assert!(muse_settings["hooks"]["Notification"].is_array());

        let _ = fs::remove_dir_all(&home);
    }
}
