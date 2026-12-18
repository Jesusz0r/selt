//! First-class `browser` tool over the native `agent-browser` CLI
//! (`v0.1.80:agent-core/main/browser.ts`).
//!
//! Strict input validation, URL scheme/origin guard, approval gate,
//! private per-process session, cancellation checks, and 32 KiB bounded output.

use std::io::Read as _;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use selt_shared::permissions::AgentPermissionMode;
use serde_json::{Value, json};

use crate::tool_dispatch::{SchemaType, ToolSchema};
use crate::tools::{BuiltinToolDef, ToolContext, ToolExecResult};

pub const BROWSER_TOOL_NAME: &str = "browser";
pub const BROWSER_OUTPUT_BYTES: usize = 32 * 1024;
const BROWSER_MAX_URL: usize = 2_048;
const BROWSER_MAX_SELECTOR: usize = 2_000;
const BROWSER_MAX_TEXT: usize = 10_000;
const BROWSER_MAX_KEY: usize = 80;
const BROWSER_MAX_WAIT_MS: u64 = 20_000;
const BROWSER_MAX_DEPTH: u64 = 50;
const BROWSER_TIMEOUT_MS: u64 = 35_000;

const VALID_ACTIONS: &[&str] = &[
    "open", "snapshot", "click", "fill", "type", "press", "wait", "get", "close",
];
const VALID_GET_PROPS: &[&str] = &["text", "html", "value", "title", "url"];

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BrowserRequest {
    Open {
        url: String,
    },
    Snapshot {
        interactive: bool,
        compact: bool,
        urls: bool,
        depth: Option<u64>,
        selector: Option<String>,
    },
    Click {
        selector: String,
    },
    Fill {
        selector: String,
        text: String,
    },
    Type {
        selector: String,
        text: String,
    },
    Press {
        key: String,
    },
    Wait {
        ms: Option<u64>,
        selector: Option<String>,
        text: Option<String>,
    },
    Get {
        property: String,
        selector: Option<String>,
    },
    Close,
}

pub fn browser_tool_definition() -> BuiltinToolDef {
    BuiltinToolDef {
        name: BROWSER_TOOL_NAME,
        wire_definition: json!({
            "name": BROWSER_TOOL_NAME,
            "description": "Control an isolated headless browser via `agent-browser` (open, snapshot, click, fill, type, press, wait, get, close).",
            "input_schema": {
                "type": "object",
                "additionalProperties": false,
                "required": ["action"],
                "properties": {
                    "action": { "type": "string", "enum": VALID_ACTIONS },
                    "url": { "type": "string" },
                    "selector": { "type": "string" },
                    "text": { "type": "string" },
                    "key": { "type": "string" },
                    "property": { "type": "string", "enum": VALID_GET_PROPS },
                    "ms": { "type": "integer", "minimum": 1, "maximum": 20000 },
                    "depth": { "type": "integer", "minimum": 1, "maximum": 50 },
                    "interactive": { "type": "boolean" },
                    "compact": { "type": "boolean" },
                    "urls": { "type": "boolean" }
                }
            }
        }),
        schema: ToolSchema {
            kind: SchemaType::Object,
            additional_properties: Some(true),
            required: vec!["action".to_string()],
            ..Default::default()
        },
    }
}

pub fn parse_browser_request(input: &Value) -> Result<BrowserRequest, String> {
    let obj = input
        .as_object()
        .ok_or_else(|| "browser input must be a JSON object".to_string())?;
    let action = obj
        .get("action")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "browser action is required".to_string())?;
    if !VALID_ACTIONS.contains(&action) {
        return Err(format!("unsupported browser action '{action}'"));
    }

    let req_str = |k: &str, max: usize| -> Result<String, String> {
        let s = obj
            .get(k)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .ok_or_else(|| format!("browser '{action}' requires non-empty '{k}'"))?;
        if s.len() > max {
            return Err(format!("browser '{k}' exceeds {max} bytes"));
        }
        Ok(s.to_string())
    };
    let opt_str = |k: &str, max: usize| -> Result<Option<String>, String> {
        let Some(v) = obj.get(k) else {
            return Ok(None);
        };
        if v.is_null() {
            return Ok(None);
        }
        let s = v
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| format!("browser '{k}' must be a non-empty string"))?;
        if s.len() > max {
            return Err(format!("browser '{k}' exceeds {max} bytes"));
        }
        Ok(Some(s.to_string()))
    };

    match action {
        "open" => {
            let url = req_str("url", BROWSER_MAX_URL)?;
            validate_browser_url(&url)?;
            Ok(BrowserRequest::Open { url })
        }
        "snapshot" => {
            let depth = match obj.get("depth") {
                None | Some(Value::Null) => None,
                Some(v) => {
                    let d = v
                        .as_u64()
                        .ok_or_else(|| "browser 'depth' must be an integer".to_string())?;
                    if d == 0 || d > BROWSER_MAX_DEPTH {
                        return Err(format!("browser 'depth' must be 1..={BROWSER_MAX_DEPTH}"));
                    }
                    Some(d)
                }
            };
            Ok(BrowserRequest::Snapshot {
                interactive: obj
                    .get("interactive")
                    .and_then(Value::as_bool)
                    .unwrap_or(true),
                compact: obj.get("compact").and_then(Value::as_bool).unwrap_or(true),
                urls: obj.get("urls").and_then(Value::as_bool).unwrap_or(false),
                depth,
                selector: opt_str("selector", BROWSER_MAX_SELECTOR)?,
            })
        }
        "click" => Ok(BrowserRequest::Click {
            selector: req_str("selector", BROWSER_MAX_SELECTOR)?,
        }),
        "fill" => Ok(BrowserRequest::Fill {
            selector: req_str("selector", BROWSER_MAX_SELECTOR)?,
            text: req_str("text", BROWSER_MAX_TEXT)?,
        }),
        "type" => Ok(BrowserRequest::Type {
            selector: req_str("selector", BROWSER_MAX_SELECTOR)?,
            text: req_str("text", BROWSER_MAX_TEXT)?,
        }),
        "press" => Ok(BrowserRequest::Press {
            key: req_str("key", BROWSER_MAX_KEY)?,
        }),
        "wait" => {
            let ms = match obj.get("ms") {
                None | Some(Value::Null) => None,
                Some(v) => {
                    let n = v
                        .as_u64()
                        .ok_or_else(|| "browser wait 'ms' must be an integer".to_string())?;
                    if n == 0 || n > BROWSER_MAX_WAIT_MS {
                        return Err(format!(
                            "browser wait 'ms' must be 1..={BROWSER_MAX_WAIT_MS}"
                        ));
                    }
                    Some(n)
                }
            };
            let selector = opt_str("selector", BROWSER_MAX_SELECTOR)?;
            let text = opt_str("text", BROWSER_MAX_TEXT)?;
            if ms.is_none() && selector.is_none() && text.is_none() {
                return Err("browser wait requires 'ms', 'selector', or 'text'".to_string());
            }
            Ok(BrowserRequest::Wait { ms, selector, text })
        }
        "get" => {
            let property = req_str("property", 32)?;
            if !VALID_GET_PROPS.contains(&property.as_str()) {
                return Err(format!("invalid browser get property '{property}'"));
            }
            let selector = opt_str("selector", BROWSER_MAX_SELECTOR)?;
            if matches!(property.as_str(), "text" | "html" | "value") && selector.is_none() {
                return Err(format!("browser get '{property}' requires 'selector'"));
            }
            Ok(BrowserRequest::Get { property, selector })
        }
        "close" => Ok(BrowserRequest::Close),
        _ => Err(format!("unsupported browser action '{action}'")),
    }
}

fn validate_browser_url(raw: &str) -> Result<(), String> {
    let lower = raw.to_ascii_lowercase();
    if !(lower.starts_with("http://") || lower.starts_with("https://")) {
        return Err("browser url must start with http:// or https://".to_string());
    }
    let after_scheme = raw.split_once("://").map(|(_, r)| r).unwrap_or("");
    let authority = after_scheme.split('/').next().unwrap_or("");
    if authority.is_empty() || authority.contains('@') {
        return Err("browser url must not include credentials and must have a host".to_string());
    }
    let host = authority
        .split(':')
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();
    if host == "169.254.169.254" || host == "metadata.google.internal" {
        return Err("browser refuses cloud metadata endpoints".to_string());
    }
    Ok(())
}

pub fn build_browser_cli_args(req: &BrowserRequest, session: &str) -> Vec<String> {
    let mut args = vec!["--session".to_string(), session.to_string()];
    match req {
        BrowserRequest::Open { url } => {
            args.push("open".into());
            args.push(url.clone());
        }
        BrowserRequest::Snapshot {
            interactive,
            compact,
            urls,
            depth,
            selector,
        } => {
            args.push("snapshot".into());
            if *interactive {
                args.push("-i".into());
            }
            if *compact {
                args.push("-c".into());
            }
            if *urls {
                args.push("-u".into());
            }
            if let Some(d) = depth {
                args.push("-d".into());
                args.push(d.to_string());
            }
            if let Some(sel) = selector {
                args.push("-s".into());
                args.push(sel.clone());
            }
        }
        BrowserRequest::Click { selector } => {
            args.push("click".into());
            args.push(selector.clone());
        }
        BrowserRequest::Fill { selector, text } => {
            args.push("fill".into());
            args.push(selector.clone());
            args.push(text.clone());
        }
        BrowserRequest::Type { selector, text } => {
            args.push("type".into());
            args.push(selector.clone());
            args.push(text.clone());
        }
        BrowserRequest::Press { key } => {
            args.push("press".into());
            args.push(key.clone());
        }
        BrowserRequest::Wait { ms, selector, text } => {
            args.push("wait".into());
            if let Some(n) = ms {
                args.push(n.to_string());
            } else if let Some(sel) = selector {
                args.push(sel.clone());
            } else if let Some(t) = text {
                args.push("--text".into());
                args.push(t.clone());
            }
        }
        BrowserRequest::Get { property, selector } => {
            args.push("get".into());
            args.push(property.clone());
            if let Some(sel) = selector {
                args.push(sel.clone());
            }
        }
        BrowserRequest::Close => {
            args.push("close".into());
        }
    }
    args
}

pub(crate) fn is_executable_file(path: &std::path::Path) -> bool {
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

pub(crate) fn resolve_binary(env_var: &str, name: &str) -> Option<PathBuf> {
    if let Some(p) = std::env::var_os(env_var).filter(|v| !v.is_empty()) {
        let pb = PathBuf::from(p);
        if is_executable_file(&pb) {
            return Some(pb);
        }
    }
    let path_var = crate::tools::bash::trusted_path();
    for dir in std::env::split_paths(&path_var) {
        let cand = dir.join(name);
        if is_executable_file(&cand) {
            return Some(cand);
        }
    }
    None
}

pub fn is_browser_available() -> bool {
    resolve_binary("SELT_AGENT_BROWSER_BIN", "agent-browser").is_some()
}

#[cfg(unix)]
fn kill_process_group(child: &mut Child) {
    let pid = child.id();
    if pid > 1 {
        let _ = selt_shared::kill_process_group(pid, true);
    }
    let _ = child.kill();
}

#[cfg(not(unix))]
fn kill_process_group(child: &mut Child) {
    let _ = child.kill();
}

fn join_with_budget<T>(handle: std::thread::JoinHandle<T>, budget: Duration) -> Option<T> {
    let deadline = Instant::now() + budget;
    while !handle.is_finished() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    if handle.is_finished() {
        handle.join().ok()
    } else {
        None
    }
}

pub fn run_bounded_cli(
    bin: &std::path::Path,
    args: &[String],
    cwd: &std::path::Path,
    timeout_ms: u64,
    max_output: usize,
    cancel: &std::sync::atomic::AtomicBool,
) -> ToolExecResult {
    let mut cmd = Command::new(bin);
    cmd.args(args)
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    // Strip sensitive host environment variables per AGENTS.md process-isolation invariant.
    crate::tools::bash::strip_sensitive_env(&mut cmd);
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt as _;
        cmd.process_group(0);
    }
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            return ToolExecResult::err(format!("error: failed to spawn {}: {e}", bin.display()));
        }
    };

    // Drain stdout and stderr concurrently into shared sinks so large outputs (> 64 KiB) never
    // deadlock the pipe and captured bytes survive even if a daemon grandchild holds pipes open.
    let stdout_pipe = child.stdout.take();
    let stderr_pipe = child.stderr.take();
    let out_cap = max_output.saturating_add(1);
    let stdout_buf = Arc::new(Mutex::new(Vec::<u8>::new()));
    let stderr_buf = Arc::new(Mutex::new(Vec::<u8>::new()));
    let stdout_sink = Arc::clone(&stdout_buf);
    let stdout_reader = std::thread::spawn(move || {
        if let Some(mut pipe) = stdout_pipe {
            let mut chunk = [0u8; 8192];
            while let Ok(n) = pipe.read(&mut chunk) {
                if n == 0 {
                    break;
                }
                if let Ok(mut buf) = stdout_sink.lock()
                    && buf.len() < out_cap
                {
                    let take = n.min(out_cap - buf.len());
                    buf.extend_from_slice(&chunk[..take]);
                }
            }
        }
    });
    let stderr_sink = Arc::clone(&stderr_buf);
    let stderr_reader = std::thread::spawn(move || {
        if let Some(mut pipe) = stderr_pipe {
            let mut chunk = [0u8; 4096];
            while let Ok(n) = pipe.read(&mut chunk) {
                if n == 0 {
                    break;
                }
                if let Ok(mut buf) = stderr_sink.lock()
                    && buf.len() < 4096
                {
                    let take = n.min(4096 - buf.len());
                    buf.extend_from_slice(&chunk[..take]);
                }
            }
        }
    });

    let deadline = Instant::now() + Duration::from_millis(timeout_ms);
    let status = loop {
        if cancel.load(Ordering::Relaxed) {
            kill_process_group(&mut child);
            let _ = child.wait();
            let _ = join_with_budget(stdout_reader, Duration::from_millis(250));
            let _ = join_with_budget(stderr_reader, Duration::from_millis(250));
            return ToolExecResult::refused("error: tool execution cancelled by user");
        }
        if Instant::now() >= deadline {
            kill_process_group(&mut child);
            let _ = child.wait();
            let _ = join_with_budget(stdout_reader, Duration::from_millis(250));
            let _ = join_with_budget(stderr_reader, Duration::from_millis(250));
            return ToolExecResult::err(format!("error: command timed out after {timeout_ms}ms"));
        }
        match child.try_wait() {
            Ok(Some(s)) => break s,
            Ok(None) => std::thread::sleep(Duration::from_millis(20)),
            Err(e) => {
                kill_process_group(&mut child);
                let _ = child.wait();
                let _ = join_with_budget(stdout_reader, Duration::from_millis(250));
                let _ = join_with_budget(stderr_reader, Duration::from_millis(250));
                return ToolExecResult::err(format!("error: wait failed: {e}"));
            }
        }
    };

    let _ = join_with_budget(stdout_reader, Duration::from_millis(1_500));
    let _ = join_with_budget(stderr_reader, Duration::from_millis(1_500));
    let mut out = stdout_buf
        .lock()
        .map(|mut g| std::mem::take(&mut *g))
        .unwrap_or_default();
    let err_buf = stderr_buf
        .lock()
        .map(|mut g| std::mem::take(&mut *g))
        .unwrap_or_default();
    let truncated = out.len() > max_output;
    if truncated {
        let mut end = max_output;
        while end > 0 && (out[end] & 0b1100_0000) == 0b1000_0000 {
            end -= 1;
        }
        out.truncate(end);
    }
    let mut text = String::from_utf8_lossy(&out).trim().to_string();
    if truncated {
        text.push_str("\n… [truncated]");
    }
    if status.success() {
        ToolExecResult::ok(if text.is_empty() {
            "ok".to_string()
        } else {
            text
        })
    } else {
        let stderr = String::from_utf8_lossy(&err_buf).trim().to_string();
        let detail = if !stderr.is_empty() { stderr } else { text };
        ToolExecResult::err(format!(
            "error: {} exited {}: {detail}",
            bin.file_name().and_then(|s| s.to_str()).unwrap_or("cli"),
            status.code().unwrap_or(-1)
        ))
    }
}

pub fn run_browser(ctx: &ToolContext, input: &Value) -> ToolExecResult {
    if ctx.cancel.load(Ordering::Relaxed) {
        return ToolExecResult::refused("error: browser cancelled by user");
    }
    let req = match parse_browser_request(input) {
        Ok(r) => r,
        Err(e) => return ToolExecResult::refused(format!("error: {e}")),
    };
    if ctx.permission_mode != AgentPermissionMode::Always && ctx.approve_bash.is_none() {
        return ToolExecResult::refused("error: browser action denied");
    }
    let Some(bin) = resolve_binary("SELT_AGENT_BROWSER_BIN", "agent-browser") else {
        return ToolExecResult::refused(
            "error: 'agent-browser' CLI is not installed on PATH (set SELT_AGENT_BROWSER_BIN or install agent-browser)",
        );
    };
    if ctx.permission_mode != AgentPermissionMode::Always {
        let summary = format!("browser {}", input["action"].as_str().unwrap_or(""));
        let approved = ctx
            .approve_bash
            .as_ref()
            .is_some_and(|hook| hook(&summary, "browser automation action"));
        if !approved {
            return ToolExecResult::refused("error: browser action denied");
        }
    }
    let session = format!("selt-{}", std::process::id());
    let args = build_browser_cli_args(&req, &session);
    run_bounded_cli(
        &bin,
        &args,
        &ctx.cwd,
        BROWSER_TIMEOUT_MS,
        BROWSER_OUTPUT_BYTES,
        &ctx.cancel,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicBool;

    #[cfg(unix)]
    #[test]
    fn run_bounded_cli_preserves_output_when_background_child_holds_pipes_open() {
        let cancel = AtomicBool::new(false);
        let args = vec![
            "-c".to_string(),
            "printf 'captured-before-daemon\\n'; (sleep 2) &".to_string(),
        ];
        let res = run_bounded_cli(
            std::path::Path::new("/bin/sh"),
            &args,
            &std::env::temp_dir(),
            5_000,
            4096,
            &cancel,
        );
        assert!(!res.is_error, "{}", res.content);
        assert_eq!(res.content, "captured-before-daemon");
    }

    #[cfg(unix)]
    #[test]
    fn is_executable_file_requires_execute_bit() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = std::env::temp_dir().join(format!(
            "selt-browser-exec-{}",
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("fake-bin");
        std::fs::write(&file, "#!/bin/sh\n").unwrap();
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(!is_executable_file(&file));
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(is_executable_file(&file));
        assert!(!is_executable_file(&dir));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
