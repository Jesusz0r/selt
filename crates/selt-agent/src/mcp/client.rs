//! Live MCP stdio and Streamable HTTP/SSE JSON-RPC 2.0 client sessions
//! (`v0.1.80:agent-core/mcp/client.ts`).

use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock, mpsc};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use ureq::Agent;
use url::Url;

use crate::mcp::config::{
    MAX_MCP_TOOLS, MCP_CALL_MS, MCP_HANDSHAKE_MS, MCP_HTTP_BODY_BYTES, MCP_PROTOCOL,
    McpServerConfig, jail_mcp_cwd, mcp_http_url_error, parse_header_map,
};
use crate::mcp::oauth::mcp_oauth_token_for_request;
use crate::mcp::tools::{
    McpCallResult, McpClientTool, normalize_mcp_call_result, normalize_mcp_discovery,
};
use crate::tools::net::resolved_host_error;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum McpServerState {
    Connected,
    Failed,
    NeedsAuthentication,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpServerReport {
    pub name: String,
    pub tools: usize,
    pub state: McpServerState,
    pub error_code: Option<String>,
}

struct McpStdioConn {
    child: Child,
    stdin: ChildStdin,
    lines_rx: mpsc::Receiver<Option<String>>,
    next_id: u64,
}

impl McpStdioConn {
    fn spawn(cfg: &McpServerConfig, project_root: &Path) -> Result<Self, String> {
        let Some(cmd) = cfg.command.as_deref() else {
            return Err("MCP_INVALID_COMMAND".to_string());
        };
        let Some(cwd) = jail_mcp_cwd(project_root, cfg.cwd.as_deref()) else {
            return Err("MCP_CWD_OUTSIDE_PROJECT".to_string());
        };
        let mut builder = Command::new(cmd);
        builder
            .args(&cfg.args)
            .current_dir(cwd)
            .env_clear()
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        for (k, v) in std::env::vars() {
            if !crate::tools::is_stripped_child_env_key(&k) {
                builder.env(k, v);
            }
        }
        for (k, v) in &cfg.env {
            builder.env(k, v);
        }
        let mut child = builder.spawn().map_err(|e| match e.kind() {
            std::io::ErrorKind::NotFound => "ENOENT".to_string(),
            std::io::ErrorKind::PermissionDenied => "EACCES".to_string(),
            _ => "MCP_CONNECT_FAILED".to_string(),
        })?;
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| "MCP_CONNECT_FAILED".to_string())?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| "MCP_CONNECT_FAILED".to_string())?;
        let (lines_tx, lines_rx) = mpsc::channel();
        std::thread::spawn(move || {
            let mut reader = BufReader::new(stdout);
            let mut line = String::new();
            loop {
                line.clear();
                match reader.read_line(&mut line) {
                    Ok(0) | Err(_) => {
                        let _ = lines_tx.send(None);
                        break;
                    }
                    Ok(_) => {
                        let owned = std::mem::take(&mut line);
                        if lines_tx.send(Some(owned)).is_err() {
                            break;
                        }
                    }
                }
            }
        });
        Ok(Self {
            child,
            stdin,
            lines_rx,
            next_id: 1,
        })
    }

    fn request(&mut self, method: &str, params: Value, timeout_ms: u64) -> Result<Value, String> {
        let id = self.next_id;
        self.next_id += 1;
        let payload = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        });
        let mut line = serde_json::to_string(&payload).map_err(|e| e.to_string())?;
        line.push('\n');
        self.stdin
            .write_all(line.as_bytes())
            .and_then(|_| self.stdin.flush())
            .map_err(|_| "EPIPE".to_string())?;

        let deadline = Instant::now() + Duration::from_millis(timeout_ms.max(100));
        for _ in 0..256 {
            let Some(rem) = deadline.checked_duration_since(Instant::now()) else {
                return Err("MCP_TIMEOUT".to_string());
            };
            let raw = match self.lines_rx.recv_timeout(rem) {
                Ok(Some(s)) => s,
                Ok(None) => return Err("MCP_CONNECT_FAILED".to_string()),
                Err(mpsc::RecvTimeoutError::Timeout) => return Err("MCP_TIMEOUT".to_string()),
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    return Err("MCP_CONNECT_FAILED".to_string());
                }
            };
            let trimmed = raw.trim();
            if !trimmed.starts_with('{') {
                continue;
            }
            let Ok(msg) = serde_json::from_str::<Value>(trimmed) else {
                continue;
            };
            if msg.get("id").and_then(Value::as_u64) != Some(id) {
                continue;
            }
            if let Some(err) = msg.get("error") {
                let text = err
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or("mcp error");
                return Err(text.to_string());
            }
            return Ok(msg.get("result").cloned().unwrap_or(Value::Null));
        }
        Err("MCP_INVALID_RESPONSE".to_string())
    }

    fn notify(&mut self, method: &str, params: Value) {
        let payload = json!({
            "jsonrpc": "2.0",
            "method": method,
            "params": params,
        });
        if let Ok(mut line) = serde_json::to_string(&payload) {
            line.push('\n');
            let _ = self.stdin.write_all(line.as_bytes());
            let _ = self.stdin.flush();
        }
    }
}

impl Drop for McpStdioConn {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

struct McpHttpConn {
    url: String,
    host: String,
    port: u16,
    /// Persistent connection-pooled HTTP agent preserving TCP + TLS 1.3 keep-alive sessions
    /// across MCP JSON-RPC calls (avoids per-RPC TLS root cert reloads and handshakes).
    agent: Agent,
    extra_headers: BTreeMap<String, String>,
    allow_loopback: bool,
    auth_path: Option<PathBuf>,
    session_id: RwLock<String>,
    protocol_version: RwLock<String>,
    /// Single-flight guard serializing OAuth 2.1 refresh-token rotation across concurrent
    /// read-only RPCs (`call_batch`) so parallel calls never replay a consumed refresh token
    /// and trigger RFC 9700 token-family revocation.
    refresh_lock: Mutex<()>,
    next_id: AtomicU64,
}

fn parse_sse_rpc(text: &str, id: u64) -> Result<Value, String> {
    let normalized = text.replace("\r\n", "\n");
    for block in normalized.split("\n\n") {
        let data: Vec<&str> = block
            .lines()
            .filter_map(|line| line.strip_prefix("data:").map(str::trim_start))
            .collect();
        if data.is_empty() {
            continue;
        }
        let joined = data.join("\n");
        let Ok(msg) = serde_json::from_str::<Value>(&joined) else {
            continue;
        };
        if msg.get("id").and_then(Value::as_u64) == Some(id) {
            return Ok(msg);
        }
    }
    Err("MCP_INVALID_RESPONSE".to_string())
}

impl McpHttpConn {
    fn new(
        cfg: &McpServerConfig,
        allow_loopback: bool,
        auth_path: Option<&Path>,
    ) -> Result<Self, String> {
        let Some(url) = cfg.url.as_deref() else {
            return Err("MCP_INVALID_URL".to_string());
        };
        if mcp_http_url_error(url, allow_loopback).is_some() {
            return Err("MCP_INVALID_URL".to_string());
        }
        let parsed = Url::parse(url).map_err(|_| "MCP_INVALID_URL".to_string())?;
        let host = parsed
            .host_str()
            .ok_or_else(|| "MCP_INVALID_URL".to_string())?;
        let port = parsed
            .port_or_known_default()
            .ok_or_else(|| "MCP_INVALID_URL".to_string())?;
        if resolved_host_error(host, port, allow_loopback).is_some() {
            return Err("MCP_HOST_UNAVAILABLE".to_string());
        }
        let agent = Agent::config_builder()
            .http_status_as_error(false)
            .max_redirects(0)
            .timeout_connect(Some(Duration::from_millis(MCP_HANDSHAKE_MS)))
            .timeout_recv_body(Some(Duration::from_millis(MCP_CALL_MS)))
            .build()
            .new_agent();
        Ok(Self {
            url: url.to_string(),
            host: host.to_string(),
            port,
            agent,
            extra_headers: parse_header_map(Some(&json!(cfg.headers))),
            allow_loopback,
            auth_path: auth_path.map(Path::to_path_buf),
            session_id: RwLock::new(String::new()),
            protocol_version: RwLock::new(String::new()),
            refresh_lock: Mutex::new(()),
            next_id: AtomicU64::new(1),
        })
    }

    fn has_explicit_auth_header(&self) -> bool {
        self.extra_headers
            .keys()
            .any(|k| k.eq_ignore_ascii_case("authorization"))
    }

    fn send_once(
        &self,
        body_bytes: &[u8],
        oauth_token: Option<&str>,
        timeout_ms: u64,
    ) -> Result<(u16, String, Vec<u8>), String> {
        let mut req = self
            .agent
            .post(&self.url)
            .config()
            .timeout_global(Some(Duration::from_millis(timeout_ms)))
            .build()
            .header("content-type", "application/json")
            .header("accept", "application/json, text/event-stream");
        for (k, v) in &self.extra_headers {
            req = req.header(k.as_str(), v.as_str());
        }
        if !self.has_explicit_auth_header()
            && let Some(tok) = oauth_token
        {
            req = req.header("authorization", &format!("Bearer {tok}"));
        }
        if let Ok(pv) = self.protocol_version.read()
            && !pv.is_empty()
        {
            req = req.header("mcp-protocol-version", pv.as_str());
        }
        if let Ok(sid) = self.session_id.read()
            && !sid.is_empty()
        {
            req = req.header("mcp-session-id", sid.as_str());
        }

        let resp = req
            .send(body_bytes)
            .map_err(|e| format!("MCP_CONNECT_FAILED:{e}"))?;
        let status = resp.status().as_u16();
        if (200..300).contains(&status)
            && let Some(sid) = resp
                .headers()
                .get("mcp-session-id")
                .and_then(|v| v.to_str().ok())
            && !sid.is_empty()
            && sid.len() <= 1024
        {
            let unchanged = self
                .session_id
                .read()
                .ok()
                .is_some_and(|g| g.as_str() == sid);
            if !unchanged && let Ok(mut guard) = self.session_id.write() {
                guard.clear();
                guard.push_str(sid);
            }
        }
        let ctype = resp
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_ascii_lowercase();

        let mut reader = resp
            .into_body()
            .into_reader()
            .take((MCP_HTTP_BODY_BYTES + 1) as u64);
        let mut buf = Vec::new();
        reader
            .read_to_end(&mut buf)
            .map_err(|_| "MCP_INVALID_RESPONSE".to_string())?;
        if buf.len() > MCP_HTTP_BODY_BYTES {
            return Err("MCP_RESPONSE_TOO_LARGE".to_string());
        }
        Ok((status, ctype, buf))
    }

    fn post_rpc(
        &self,
        payload: &Value,
        timeout_ms: u64,
        expected_id: Option<u64>,
    ) -> Result<(u16, Value), String> {
        if resolved_host_error(&self.host, self.port, self.allow_loopback).is_some() {
            return Err("MCP_HOST_UNAVAILABLE".to_string());
        }
        let body_bytes = serde_json::to_vec(payload).map_err(|e| e.to_string())?;
        let oauth_tok = if !self.has_explicit_auth_header()
            && let Some(auth_path) = self.auth_path.as_deref()
        {
            // Serialize OAuth lookup/expiry-refresh so concurrent read calls don't race
            // a single-use OAuth 2.1 refresh token.
            let _refresh_guard = self.refresh_lock.lock().ok();
            mcp_oauth_token_for_request(auth_path, &self.url, self.allow_loopback, false)
        } else {
            None
        };

        let (mut status, mut ctype, mut buf) =
            self.send_once(&body_bytes, oauth_tok.as_deref(), timeout_ms)?;

        if status == 401
            && oauth_tok.is_some()
            && let Some(ref auth_path) = self.auth_path
        {
            let refreshed = {
                let _refresh_guard = self.refresh_lock.lock().ok();
                // First check whether a sibling thread already rotated and persisted a newer token.
                let latest =
                    mcp_oauth_token_for_request(auth_path, &self.url, self.allow_loopback, false);
                if latest.is_some() && latest != oauth_tok {
                    latest
                } else {
                    mcp_oauth_token_for_request(auth_path, &self.url, self.allow_loopback, true)
                }
            };
            if let Some(refreshed_tok) = refreshed
                && Some(&refreshed_tok) != oauth_tok.as_ref()
            {
                (status, ctype, buf) =
                    self.send_once(&body_bytes, Some(&refreshed_tok), timeout_ms)?;
            }
        }

        if status == 401 || status == 403 {
            return Err(format!("HTTP_{status}"));
        }
        if !(200..300).contains(&status) {
            return Err(format!("HTTP_{status}"));
        }
        let Some(id) = expected_id else {
            return Ok((status, Value::Null));
        };
        let text = String::from_utf8(buf).map_err(|_| "MCP_INVALID_RESPONSE".to_string())?;
        let msg = if ctype.contains("text/event-stream") {
            parse_sse_rpc(&text, id)?
        } else {
            serde_json::from_str::<Value>(&text).map_err(|_| "MCP_INVALID_RESPONSE".to_string())?
        };
        if let Some(err) = msg.get("error") {
            let reason = err
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("mcp error");
            return Err(reason.to_string());
        }
        Ok((status, msg.get("result").cloned().unwrap_or(Value::Null)))
    }

    fn request(&self, method: &str, params: Value, timeout_ms: u64) -> Result<Value, String> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let payload = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        });
        let (_, result) = self.post_rpc(&payload, timeout_ms, Some(id))?;
        if method == "initialize" {
            let negotiated = result
                .get("protocolVersion")
                .and_then(Value::as_str)
                .filter(|v| !v.is_empty() && v.len() <= 64)
                .unwrap_or(MCP_PROTOCOL);
            if let Ok(mut guard) = self.protocol_version.write() {
                guard.clear();
                guard.push_str(negotiated);
            }
        }
        Ok(result)
    }

    fn notify(&self, method: &str, params: Value) {
        let payload = json!({
            "jsonrpc": "2.0",
            "method": method,
            "params": params,
        });
        let _ = self.post_rpc(&payload, MCP_HANDSHAKE_MS, None);
    }
}

enum McpConn {
    Stdio(Mutex<McpStdioConn>),
    Http(Arc<McpHttpConn>),
}

impl McpConn {
    fn request(&self, method: &str, params: Value, timeout_ms: u64) -> Result<Value, String> {
        match self {
            Self::Stdio(s) => s
                .lock()
                .map_err(|_| "MCP_CONNECT_FAILED".to_string())?
                .request(method, params, timeout_ms),
            Self::Http(h) => h.request(method, params, timeout_ms),
        }
    }

    fn notify(&self, method: &str, params: Value) {
        match self {
            Self::Stdio(s) => {
                if let Ok(mut guard) = s.lock() {
                    guard.notify(method, params);
                }
            }
            Self::Http(h) => h.notify(method, params),
        }
    }
}

type ServerConnectOutcome<'a> = (
    &'a McpServerConfig,
    Result<(McpConn, Vec<McpClientTool>), String>,
);

fn connect_one_server(
    cfg: &McpServerConfig,
    project_root: &Path,
    allow_loopback: bool,
    auth_path: Option<&Path>,
) -> Result<(McpConn, Vec<McpClientTool>), String> {
    let conn = if cfg.url.is_some() {
        McpHttpConn::new(cfg, allow_loopback, auth_path).map(|h| McpConn::Http(Arc::new(h)))?
    } else {
        McpStdioConn::spawn(cfg, project_root).map(|s| McpConn::Stdio(Mutex::new(s)))?
    };

    let init_params = json!({
        "protocolVersion": MCP_PROTOCOL,
        "capabilities": {},
        "clientInfo": { "name": "selt", "version": env!("CARGO_PKG_VERSION") }
    });
    conn.request("initialize", init_params, MCP_HANDSHAKE_MS)?;
    conn.notify("notifications/initialized", json!({}));

    let mut raw_tools: Vec<Value> = Vec::new();
    let mut cursor: Option<String> = None;
    for _ in 0..16 {
        let params = match &cursor {
            Some(c) => json!({ "cursor": c }),
            None => json!({}),
        };
        let list_res = conn.request("tools/list", params, MCP_HANDSHAKE_MS)?;
        if let Some(arr) = list_res.get("tools").and_then(Value::as_array) {
            raw_tools.extend(arr.iter().cloned());
        }
        cursor = list_res
            .get("nextCursor")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string);
        if cursor.is_none() || raw_tools.len() >= MAX_MCP_TOOLS {
            break;
        }
    }
    let discovered = normalize_mcp_discovery(&cfg.name, &raw_tools);
    Ok((conn, discovered))
}

#[derive(Default)]
pub struct McpSession {
    pub tools: Vec<McpClientTool>,
    pub notes: Vec<String>,
    pub servers: Vec<McpServerReport>,
    conns: BTreeMap<String, McpConn>,
}

impl McpSession {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn connect(
        &mut self,
        configs: &[McpServerConfig],
        project_root: &Path,
        allow_loopback: bool,
    ) {
        self.connect_with_auth(configs, project_root, allow_loopback, None);
    }

    pub fn connect_with_auth(
        &mut self,
        configs: &[McpServerConfig],
        project_root: &Path,
        allow_loopback: bool,
        auth_path: Option<&Path>,
    ) {
        // Deduplicate & filter already-connected servers while preserving config order.
        let mut pending: Vec<&McpServerConfig> = Vec::new();
        let mut seen_names: std::collections::BTreeSet<&str> = std::collections::BTreeSet::new();
        for cfg in configs {
            if !self.conns.contains_key(&cfg.name) && seen_names.insert(cfg.name.as_str()) {
                pending.push(cfg);
            }
        }
        if pending.is_empty() {
            return;
        }

        // Connect multiple MCP servers concurrently so total handshake latency is max(t_i)
        // instead of sum(t_i).
        let results: Vec<ServerConnectOutcome<'_>> = if pending.len() == 1 {
            let cfg = pending[0];
            vec![(
                cfg,
                connect_one_server(cfg, project_root, allow_loopback, auth_path),
            )]
        } else {
            std::thread::scope(|scope| {
                let handles: Vec<_> = pending
                    .into_iter()
                    .map(|cfg| {
                        (
                            cfg,
                            scope.spawn(move || {
                                connect_one_server(cfg, project_root, allow_loopback, auth_path)
                            }),
                        )
                    })
                    .collect();
                handles
                    .into_iter()
                    .map(|(cfg, h)| {
                        let res = h
                            .join()
                            .unwrap_or_else(|_| Err("MCP_CONNECT_PANICKED".to_string()));
                        (cfg, res)
                    })
                    .collect()
            })
        };

        for (cfg, res) in results {
            match res {
                Ok((conn, discovered_all)) => {
                    let remaining = MAX_MCP_TOOLS.saturating_sub(self.tools.len());
                    let discovered: Vec<McpClientTool> =
                        discovered_all.into_iter().take(remaining).collect();
                    let count = discovered.len();
                    self.tools.extend(discovered);
                    self.conns.insert(cfg.name.clone(), conn);
                    self.servers.retain(|s| s.name != cfg.name);
                    self.servers.push(McpServerReport {
                        name: cfg.name.clone(),
                        tools: count,
                        state: McpServerState::Connected,
                        error_code: None,
                    });
                }
                Err(code) => {
                    let needs_auth = code == "HTTP_401" || code == "HTTP_403";
                    self.servers.retain(|s| s.name != cfg.name);
                    self.servers.push(McpServerReport {
                        name: cfg.name.clone(),
                        tools: 0,
                        state: if needs_auth {
                            McpServerState::NeedsAuthentication
                        } else {
                            McpServerState::Failed
                        },
                        error_code: Some(code.clone()),
                    });
                    self.notes.push(format!("{}: {code}", cfg.name));
                }
            }
        }
    }

    pub fn call(&self, qualified_name: &str, args: &Value) -> McpCallResult {
        let Some(tool) = self.tools.iter().find(|t| t.name == qualified_name) else {
            return McpCallResult {
                content: format!("error: unknown MCP tool '{qualified_name}'"),
                is_error: true,
                truncated: false,
            };
        };
        let Some(conn) = self.conns.get(&tool.server) else {
            return McpCallResult {
                content: format!("error: MCP server '{}' is not connected", tool.server),
                is_error: true,
                truncated: false,
            };
        };
        let params = json!({
            "name": tool.original.as_str(),
            "arguments": if args.is_object() { args.clone() } else { json!({}) },
        });
        match conn.request("tools/call", params, MCP_CALL_MS) {
            Ok(res) => normalize_mcp_call_result(&res),
            Err(err) => McpCallResult {
                content: format!("error: mcp {}: {err}", tool.server),
                is_error: true,
                truncated: false,
            },
        }
    }

    /// Execute a wave of 2+ read-only MCP calls concurrently (HTTP servers run in parallel over
    /// keep-alive connections; distinct stdio servers run in parallel while calls to the same
    /// stdio server serialize safely on its per-server mutex).
    pub fn call_batch(&self, calls: &[(usize, String, Value)]) -> Vec<(usize, McpCallResult, u64)> {
        if calls.len() <= 1 {
            return calls
                .iter()
                .map(|(idx, name, args)| {
                    let started = Instant::now();
                    let res = self.call(name, args);
                    (*idx, res, started.elapsed().as_millis() as u64)
                })
                .collect();
        }
        std::thread::scope(|scope| {
            let handles: Vec<_> = calls
                .iter()
                .map(|(idx, name, args)| {
                    let idx = *idx;
                    let name = name.as_str();
                    (
                        idx,
                        scope.spawn(move || {
                            let started = Instant::now();
                            let res = self.call(name, args);
                            (res, started.elapsed().as_millis() as u64)
                        }),
                    )
                })
                .collect();
            handles
                .into_iter()
                .map(|(idx, h)| {
                    let (res, duration_ms) = h.join().unwrap_or_else(|_| {
                        (
                            McpCallResult {
                                content: "error: MCP worker panicked".to_string(),
                                is_error: true,
                                truncated: false,
                            },
                            0,
                        )
                    });
                    (idx, res, duration_ms)
                })
                .collect()
        })
    }

    pub fn shutdown(&mut self) {
        self.conns.clear();
        self.tools.clear();
    }
}
