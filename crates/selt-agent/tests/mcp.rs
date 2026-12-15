//! Phase 5 Block 5A MCP subsystem tests: config, presets, SSRF, tool normalization,
//! result bounding, slash command parsing, HTTP/SSE loopback server, and stdio server.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fs;
use std::io::{ErrorKind, Read as _, Write as _};
use std::net::TcpListener;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use selt_agent::engine::{AgentConfig, AgentEngine, SubagentRuntimeConfig};
use selt_agent::mcp::client::{McpServerState, McpSession};
use selt_agent::mcp::command::{McpSlash, format_mcp_presets, format_mcp_status, parse_mcp_slash};
use selt_agent::mcp::config::{
    MAX_MCP_SERVERS, MCP_CATALOG, MCP_RESULT_BYTES, McpConfigEdit, McpServerConfig,
    apply_mcp_config_edit, find_mcp_preset, inspect_mcp_config, jail_mcp_cwd, mcp_http_url_error,
    parse_header_map, parse_mcp_config, read_mcp_config_file, write_mcp_config_file,
};
use selt_agent::mcp::oauth::{
    authenticate_mcp_server, mcp_oauth_resource_urls_with_loopback, mcp_oauth_token_for_request,
    parse_www_authenticate, read_mcp_auth_store_with_loopback,
    remove_mcp_oauth_token_with_loopback,
};
use selt_agent::mcp::tools::{mcp_tool_name, normalize_mcp_call_result, normalize_mcp_discovery};
use selt_agent::models::EffortLevel;
use selt_agent::protocol::client::ProviderTransport;
use selt_agent::protocol::wire::{
    ModelResponse, ResponseUsage, StopReason, StreamDelta, TurnRequestParams,
};
use selt_agent::providers::ProviderId;
use selt_agent::session::SessionBundle;
use selt_agent::sidecar::SidecarWriter;
use selt_shared::permissions::{AgentPermissionMode, ProjectPermissionRules};
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};

static MCP_SEQ: AtomicU64 = AtomicU64::new(0);

fn temp_dir(label: &str) -> PathBuf {
    let n = MCP_SEQ.fetch_add(1, Ordering::Relaxed);
    let dir =
        std::env::temp_dir().join(format!("selt-mcp-test-{label}-{}-{n}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn mcp_config_presets_ssrf_headers_and_edits() {
    assert_eq!(MCP_CATALOG.len(), 6);
    assert_eq!(
        find_mcp_preset("RAILWAY").unwrap().url,
        "https://mcp.railway.com"
    );

    // SSRF: http:// and private IPs rejected by default; https:// public accepted.
    assert!(mcp_http_url_error("http://127.0.0.1:8080/mcp", false).is_some());
    assert!(mcp_http_url_error("https://169.254.169.254/latest", false).is_some());
    assert!(mcp_http_url_error("https://mcp.vercel.com", false).is_none());
    assert!(mcp_http_url_error("http://127.0.0.1:8080/mcp", true).is_none());

    // Header filtering drops reserved framing/MCP headers and control chars.
    let headers = parse_header_map(Some(&json!({
        "Host": "evil.example",
        "Content-Type": "text/plain",
        "MCP-Session-Id": "forged",
        "Authorization": "Bearer secret",
        "X-Custom": "ok",
        "Bad\nKey": "x"
    })));
    assert_eq!(headers.len(), 2);
    assert_eq!(
        headers.get("Authorization").map(String::as_str),
        Some("Bearer secret")
    );
    assert_eq!(headers.get("X-Custom").map(String::as_str), Some("ok"));

    // Parse enforces disabled removal + 8-server cap.
    let mut map = serde_json::Map::new();
    for i in 0..10 {
        map.insert(
            format!("srv{i}"),
            json!({"command": "echo", "args": [format!("{i}")]}),
        );
    }
    map.insert("srv0".into(), json!({"command": "echo", "disabled": true}));
    let parsed = parse_mcp_config(&json!({"mcpServers": map}), false);
    assert_eq!(parsed.len(), MAX_MCP_SERVERS);
    assert!(!parsed.iter().any(|s| s.name == "srv0"));

    // Atomic file read/edit/write round-trip.
    let dir = temp_dir("cfg-edit");
    let cfg_path = dir.join("mcp.json");
    let (init, missing) = read_mcp_config_file(&cfg_path).unwrap();
    assert!(missing);
    let edited = apply_mcp_config_edit(
        &init,
        &McpConfigEdit::AddHttp {
            name: "stripe".into(),
            url: "https://mcp.stripe.com".into(),
            headers: BTreeMap::from([("Authorization".into(), "Bearer tok".into())]),
        },
        false,
    )
    .unwrap();
    let disabled = apply_mcp_config_edit(
        &edited,
        &McpConfigEdit::Disable {
            name: "stripe".into(),
        },
        false,
    )
    .unwrap();
    write_mcp_config_file(&cfg_path, &disabled).unwrap();
    let (reloaded, missing2) = read_mcp_config_file(&cfg_path).unwrap();
    assert!(!missing2);
    let inv = inspect_mcp_config(&reloaded, &BTreeSet::new(), false);
    assert_eq!(inv.len(), 1);
    assert!(inv[0].disabled);
    assert!(format_mcp_presets(&inv).contains("[disabled]"));
    assert!(format_mcp_status(&inv, None).contains("disabled"));

    // cwd jailing blocks escapes outside project root.
    assert!(jail_mcp_cwd(&dir, Some("sub/ok")).is_some());
    assert!(jail_mcp_cwd(&dir, Some("../../etc")).is_none());
}

#[test]
fn mcp_tool_names_result_normalization_and_slash_parser() {
    let long = mcp_tool_name(
        "very_long_server_identifier_name",
        "even_longer_tool_method_identifier_xyz",
    );
    assert!(long.starts_with("mcp_"));
    assert!(long.len() <= 64);

    // structuredContent deduplicates matching JSON text block and caps 20 KiB output.
    let big = "a".repeat(MCP_RESULT_BYTES + 200);
    let res = normalize_mcp_call_result(&json!({
        "structuredContent": {"b": 2, "a": 1},
        "content": [
            {"type": "text", "text": "{\"a\":1,\"b\":2}"},
            {"type": "image", "mimeType": "image/png"},
            {"type": "text", "text": big}
        ]
    }));
    assert!(!res.is_error);
    assert!(res.truncated);
    assert!(
        res.content
            .contains("[mcp structuredContent] {\"a\":1,\"b\":2}")
    );
    assert_eq!(res.content.matches("{\"a\":1,\"b\":2}").count(), 1);
    assert!(res.content.contains("[mcp image omitted: binary payload]"));
    assert!(res.content.ends_with("\n[truncated]"));

    assert_eq!(parse_mcp_slash("/mcp"), Ok(McpSlash::List));
    assert_eq!(parse_mcp_slash("/mcp presets"), Ok(McpSlash::Presets));
    assert_eq!(parse_mcp_slash("/mcp reconnect"), Ok(McpSlash::Reconnect));
    assert_eq!(
        parse_mcp_slash("/mcp add railway --token=tok-1"),
        Ok(McpSlash::AddPreset {
            preset_id: "railway".into(),
            token: Some("tok-1".into()),
        })
    );
    assert!(matches!(
        parse_mcp_slash("/mcp add stdio demo --env K=V -- npx -y @org/pkg"),
        Ok(McpSlash::Edit(McpConfigEdit::AddStdio { .. }))
    ));
    assert!(parse_mcp_slash("/mcp add unknown-preset").is_err());

    let tools = normalize_mcp_discovery(
        "demo",
        &[
            json!({"name": "ping", "description": "Ping!", "inputSchema": {"type": "object", "properties": {}}}),
        ],
    );
    assert_eq!(tools.len(), 1);
    assert_eq!(tools[0].name, "mcp_demo_ping");
}

#[test]
fn mcp_http_sse_and_stdio_end_to_end_sessions() {
    let dir = temp_dir("e2e");

    // 1. Mock Streamable HTTP + SSE MCP server on 127.0.0.1:0.
    let (base, stop, srv_handle) = spawn_stop_http_server(move |_target, _headers, body_str| {
        let msg: Value = serde_json::from_str(body_str.trim()).unwrap_or(Value::Null);
        let method = msg.get("method").and_then(Value::as_str).unwrap_or("");
        let id = msg.get("id").and_then(Value::as_u64);
        let (ctype, payload) = match method {
            "initialize" => (
                "application/json",
                json!({"jsonrpc": "2.0", "id": id, "result": {"protocolVersion": "2025-06-18", "capabilities": {}}})
                    .to_string(),
            ),
            "notifications/initialized" => ("application/json", "{}".to_string()),
            "tools/list" => (
                "application/json",
                json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": {"tools": [{"name": "greet", "description": "Greet user", "inputSchema": {"type": "object"}}]}
                })
                .to_string(),
            ),
            "tools/call" => {
                let who = msg["params"]["arguments"]["who"].as_str().unwrap_or("world");
                let sse_ev = json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": {"content": [{"type": "text", "text": format!("hello {who} via sse")}]}
                });
                ("text/event-stream", format!("event: message\ndata: {sse_ev}\n\n"))
            }
            _ => ("application/json", "{}".to_string()),
        };
        (
            200,
            ctype.to_string(),
            vec![("MCP-Session-Id", "sess-42".into())],
            payload,
        )
    });

    // 2. Stdio MCP script written to temp file (reads 4 JSON-RPC lines, replies on stdout).
    let stdio_script = dir.join("stdio_mcp.sh");
    fs::write(
        &stdio_script,
        concat!(
            "#!/bin/sh\n",
            "while IFS= read -r line; do\n",
            "  case \"$line\" in\n",
            "    *'\"initialize\"'*) printf '%s\\n' '{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{\"protocolVersion\":\"2025-06-18\"}}' ;;\n",
            "    *'\"tools/list\"'*) printf '%s\\n' '{\"jsonrpc\":\"2.0\",\"id\":2,\"result\":{\"tools\":[{\"name\":\"add\",\"inputSchema\":{\"type\":\"object\"}}]}}' ;;\n",
            "    *'\"tools/call\"'*) printf '%s\\n' '{\"jsonrpc\":\"2.0\",\"id\":3,\"result\":{\"content\":[{\"type\":\"text\",\"text\":\"sum=7\"}]}}' ;;\n",
            "  esac\n",
            "done\n"
        ),
    )
    .unwrap();

    let mut session = McpSession::new();
    session.connect(
        &[
            McpServerConfig {
                name: "httpdemo".into(),
                command: None,
                args: Vec::new(),
                env: BTreeMap::new(),
                cwd: None,
                url: Some(format!("{base}/mcp")),
                headers: BTreeMap::new(),
            },
            McpServerConfig {
                name: "stdiodemo".into(),
                command: Some("/bin/sh".into()),
                args: vec![stdio_script.to_string_lossy().into_owned()],
                env: BTreeMap::new(),
                cwd: None,
                url: None,
                headers: BTreeMap::new(),
            },
        ],
        &dir,
        true,
    );

    assert_eq!(session.servers.len(), 2);
    assert!(
        session
            .servers
            .iter()
            .all(|s| s.state == McpServerState::Connected)
    );
    assert!(session.tools.iter().any(|t| t.name == "mcp_httpdemo_greet"));
    assert!(session.tools.iter().any(|t| t.name == "mcp_stdiodemo_add"));

    let http_out = session.call("mcp_httpdemo_greet", &json!({"who": "selt"}));
    assert!(!http_out.is_error);
    assert_eq!(http_out.content, "hello selt via sse");

    let stdio_out = session.call("mcp_stdiodemo_add", &json!({}));
    assert!(!stdio_out.is_error);
    assert_eq!(stdio_out.content, "sum=7");

    session.shutdown();
    stop.store(true, Ordering::Relaxed);
    let _ = srv_handle.join();
}

fn spawn_stop_http_server<F>(handler: F) -> (String, Arc<AtomicBool>, std::thread::JoinHandle<()>)
where
    F: Fn(
            &str,
            &BTreeMap<String, String>,
            &str,
        ) -> (u16, String, Vec<(&'static str, String)>, String)
        + Send
        + 'static,
{
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let base = format!("http://{addr}");
    listener.set_nonblocking(true).unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let stop_bg = Arc::clone(&stop);
    let handle = std::thread::spawn(move || {
        while !stop_bg.load(Ordering::Relaxed) {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    let mut raw = Vec::new();
                    let mut tmp = [0u8; 4096];
                    let _ = stream.set_read_timeout(Some(Duration::from_millis(500)));
                    let header_end;
                    loop {
                        let n = stream.read(&mut tmp).unwrap_or(0);
                        if n == 0 {
                            header_end = raw.windows(4).position(|w| w == b"\r\n\r\n");
                            break;
                        }
                        raw.extend_from_slice(&tmp[..n]);
                        if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                            header_end = Some(pos);
                            break;
                        }
                    }
                    let head_len = header_end.unwrap_or(raw.len());
                    let head_str = String::from_utf8_lossy(&raw[..head_len]).into_owned();
                    let mut headers = BTreeMap::new();
                    let mut content_len = 0usize;
                    let mut req_target = "/";
                    for (idx, line) in head_str.lines().enumerate() {
                        if idx == 0 {
                            req_target = line.split_whitespace().nth(1).unwrap_or("/");
                            continue;
                        }
                        if let Some((k, v)) = line.split_once(':') {
                            let kl = k.trim().to_ascii_lowercase();
                            let vt = v.trim().to_string();
                            if kl == "content-length" {
                                content_len = vt.parse().unwrap_or(0);
                            }
                            headers.insert(kl, vt);
                        }
                    }
                    let body_start = header_end.map(|p| p + 4).unwrap_or(raw.len());
                    while raw.len().saturating_sub(body_start) < content_len {
                        let n = stream.read(&mut tmp).unwrap_or(0);
                        if n == 0 {
                            break;
                        }
                        raw.extend_from_slice(&tmp[..n]);
                    }
                    let body_end = (body_start + content_len).min(raw.len());
                    let body = String::from_utf8_lossy(&raw[body_start..body_end]).into_owned();
                    let (status, ctype, extra_hdrs, resp_body) =
                        handler(req_target, &headers, &body);
                    let mut resp = format!(
                        "HTTP/1.1 {status} OK\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nConnection: close\r\n",
                        resp_body.len()
                    );
                    for (k, v) in extra_hdrs {
                        resp.push_str(&format!("{k}: {v}\r\n"));
                    }
                    resp.push_str("\r\n");
                    resp.push_str(&resp_body);
                    let _ = stream.write_all(resp.as_bytes());
                }
                Err(e) if e.kind() == ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(15));
                }
                Err(_) => break,
            }
        }
    });
    (base, stop, handle)
}

#[test]
fn mcp_oauth_pkce_discovery_token_vault_and_refresh_e2e() {
    let parsed = parse_www_authenticate(
        "Bearer resource_metadata=\"https://api.example/.well-known/oauth-protected-resource\", scope=\"read write\"",
    );
    assert_eq!(
        parsed.get("resource_metadata").map(String::as_str),
        Some("https://api.example/.well-known/oauth-protected-resource")
    );
    assert_eq!(parsed.get("scope").map(String::as_str), Some("read write"));

    let expected_challenge: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
    let chall_srv = Arc::clone(&expected_challenge);

    // Reserve base URL via pre-bound listener replacement isn't needed if handler computes nothing host-specific
    // Wait: discovery JSON must embed the server's own address! Put it in a shared slot right after bind.
    let base_slot: Arc<Mutex<String>> = Arc::new(Mutex::new(String::new()));
    let base_srv = Arc::clone(&base_slot);

    let (base, stop, handle) = spawn_stop_http_server(move |target, headers, body| {
        let base_url = base_srv.lock().unwrap().clone();
        match target {
            "/.well-known/oauth-protected-resource"
            | "/.well-known/oauth-protected-resource/mcp" => (
                200,
                "application/json".into(),
                Vec::new(),
                json!({
                    "resource": format!("{base_url}/mcp"),
                    "authorization_servers": [format!("{base_url}/as")],
                    "scopes_supported": ["mcp:read"]
                })
                .to_string(),
            ),
            "/.well-known/oauth-authorization-server/as" => (
                200,
                "application/json".into(),
                Vec::new(),
                json!({
                    "authorization_endpoint": format!("{base_url}/authorize"),
                    "token_endpoint": format!("{base_url}/token"),
                    "registration_endpoint": format!("{base_url}/register"),
                    "code_challenge_methods_supported": ["S256"],
                    "scopes_supported": ["mcp:read", "offline_access"],
                    "grant_types_supported": ["authorization_code", "refresh_token"]
                })
                .to_string(),
            ),
            "/register" => (
                201,
                "application/json".into(),
                Vec::new(),
                json!({"client_id": "dyn-client-1"}).to_string(),
            ),
            "/token" => {
                let form: BTreeMap<String, String> = url::form_urlencoded::parse(body.as_bytes())
                    .map(|(k, v)| (k.into_owned(), v.into_owned()))
                    .collect();
                match form.get("grant_type").map(String::as_str) {
                    Some("authorization_code") => {
                        let verifier = form.get("code_verifier").map(String::as_str).unwrap_or("");
                        use base64::Engine as _;
                        let computed = base64::engine::general_purpose::URL_SAFE_NO_PAD
                            .encode(Sha256::digest(verifier.as_bytes()));
                        let recorded = chall_srv.lock().unwrap().clone().unwrap_or_default();
                        assert_eq!(computed, recorded);
                        assert_eq!(form.get("code").map(String::as_str), Some("code-123"));
                        (
                            200,
                            "application/json".into(),
                            Vec::new(),
                            json!({
                                "access_token": "tok-v1",
                                "refresh_token": "ref-v1",
                                "expires_in": 3600,
                                "scope": "mcp:read offline_access"
                            })
                            .to_string(),
                        )
                    }
                    Some("refresh_token") => {
                        assert_eq!(
                            form.get("refresh_token").map(String::as_str),
                            Some("ref-v1")
                        );
                        (
                            200,
                            "application/json".into(),
                            Vec::new(),
                            json!({
                                "access_token": "tok-v2",
                                "refresh_token": "ref-v2",
                                "expires_in": 3600
                            })
                            .to_string(),
                        )
                    }
                    _ => (400, "application/json".into(), Vec::new(), "{}".into()),
                }
            }
            "/mcp" => {
                let auth = headers
                    .get("authorization")
                    .map(String::as_str)
                    .unwrap_or("");
                if auth != "Bearer tok-v1" && auth != "Bearer tok-v2" {
                    return (
                        401,
                        "application/json".into(),
                        vec![(
                            "WWW-Authenticate",
                            format!(
                                "Bearer resource_metadata=\"{base_url}/.well-known/oauth-protected-resource\", scope=\"mcp:read\""
                            ),
                        )],
                        "{}".into(),
                    );
                }
                let rpc: Value = serde_json::from_str(body.trim()).unwrap_or(Value::Null);
                let id = rpc.get("id").and_then(Value::as_u64);
                let resp = match rpc.get("method").and_then(Value::as_str).unwrap_or("") {
                    "initialize" => {
                        json!({"jsonrpc":"2.0","id":id,"result":{"protocolVersion":"2025-06-18"}})
                    }
                    "tools/list" => json!({
                        "jsonrpc":"2.0","id":id,
                        "result":{"tools":[{"name":"ping","annotations":{"readOnlyHint":true},"inputSchema":{"type":"object"}}]}
                    }),
                    "tools/call" => {
                        json!({"jsonrpc":"2.0","id":id,"result":{"content":[{"type":"text","text":"pong"}]}})
                    }
                    _ => json!({}),
                };
                (200, "application/json".into(), Vec::new(), resp.to_string())
            }
            _ => (404, "text/plain".into(), Vec::new(), "not found".into()),
        }
    });
    *base_slot.lock().unwrap() = base.clone();

    let dir = temp_dir("oauth-e2e");
    let auth_path = dir.join("mcp-auth.json");
    let server_url = format!("{base}/mcp");
    let cfg = vec![McpServerConfig {
        name: "oauthdemo".into(),
        command: None,
        args: Vec::new(),
        env: BTreeMap::new(),
        cwd: None,
        url: Some(server_url.clone()),
        headers: BTreeMap::new(),
    }];

    // Unauthenticated connect fails with NeedsAuthentication.
    let mut unauth = McpSession::new();
    unauth.connect_with_auth(&cfg, &dir, true, Some(&auth_path));
    assert_eq!(unauth.servers[0].state, McpServerState::NeedsAuthentication);

    // Run full PKCE + dynamic client registration + loopback callback OAuth flow.
    let cancel = AtomicBool::new(false);
    let chall_cb = Arc::clone(&expected_challenge);
    authenticate_mcp_server(
        &auth_path,
        &server_url,
        true,
        move |auth_url| {
            let parsed = url::Url::parse(auth_url).unwrap();
            let params: BTreeMap<String, String> = parsed
                .query_pairs()
                .map(|(k, v)| (k.into_owned(), v.into_owned()))
                .collect();
            assert_eq!(
                params.get("code_challenge_method").map(String::as_str),
                Some("S256")
            );
            assert!(
                params
                    .get("scope")
                    .is_some_and(|s| s.contains("offline_access"))
            );
            *chall_cb.lock().unwrap() = params.get("code_challenge").cloned();
            let redirect_uri = params.get("redirect_uri").unwrap();
            let state = params.get("state").unwrap();
            let mut cb_url = url::Url::parse(redirect_uri).unwrap();
            cb_url
                .query_pairs_mut()
                .append_pair("code", "code-123")
                .append_pair("state", state);
            let resp = ureq::get(cb_url.as_str()).call().unwrap();
            assert_eq!(resp.status().as_u16(), 200);
            Ok(())
        },
        &cancel,
        Some(5_000),
    )
    .unwrap();

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let mode = fs::metadata(&auth_path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }
    let stored_urls = mcp_oauth_resource_urls_with_loopback(&auth_path, true);
    assert!(stored_urls.contains(&server_url));

    // Authenticated connect now succeeds and calls tool using Bearer tok-v1.
    let mut authed = McpSession::new();
    authed.connect_with_auth(&cfg, &dir, true, Some(&auth_path));
    assert_eq!(authed.servers[0].state, McpServerState::Connected);
    let out = authed.call("mcp_oauthdemo_ping", &json!({}));
    assert!(!out.is_error);
    assert_eq!(out.content, "pong");
    authed.shutdown();

    // Force refresh exchanges ref-v1 -> tok-v2 and persists updated record.
    let refreshed = mcp_oauth_token_for_request(&auth_path, &server_url, true, true);
    assert_eq!(refreshed.as_deref(), Some("tok-v2"));
    let store = read_mcp_auth_store_with_loopback(&auth_path, true);
    assert_eq!(
        store.get(&server_url).map(|r| r.access_token.as_str()),
        Some("tok-v2")
    );

    // Logout removes stored token cleanly.
    assert!(remove_mcp_oauth_token_with_loopback(&auth_path, &server_url, true).unwrap());
    assert!(!remove_mcp_oauth_token_with_loopback(&auth_path, &server_url, true).unwrap());

    stop.store(true, Ordering::Relaxed);
    let _ = handle.join();
}

struct MockTransport {
    responses: Mutex<VecDeque<ModelResponse>>,
    seen_tool_names: Arc<Mutex<Vec<Vec<String>>>>,
}

impl MockTransport {
    fn new(responses: Vec<ModelResponse>, seen_tool_names: Arc<Mutex<Vec<Vec<String>>>>) -> Self {
        Self {
            responses: Mutex::new(responses.into()),
            seen_tool_names,
        }
    }
}

impl ProviderTransport for MockTransport {
    fn stream_turn(
        &self,
        params: &TurnRequestParams<'_>,
        _cancel: &AtomicBool,
        on_delta: &mut dyn FnMut(StreamDelta),
    ) -> Result<ModelResponse, String> {
        let names: Vec<String> = params
            .tools
            .iter()
            .filter_map(|t| {
                t.get("name")
                    .and_then(Value::as_str)
                    .map(ToString::to_string)
            })
            .collect();
        self.seen_tool_names.lock().unwrap().push(names);
        let resp = self
            .responses
            .lock()
            .unwrap()
            .pop_front()
            .ok_or_else(|| "no mock response queued".to_string())?;
        for b in &resp.blocks {
            if b.get("type").and_then(Value::as_str) == Some("text")
                && let Some(t) = b.get("text").and_then(Value::as_str)
            {
                on_delta(StreamDelta::Text(t.to_string()));
            }
        }
        Ok(resp)
    }
}

fn tool_use_resp(calls: Vec<(&str, &str, Value)>) -> ModelResponse {
    ModelResponse {
        blocks: calls
            .into_iter()
            .map(|(id, name, input)| json!({"type": "tool_use", "id": id, "name": name, "input": input}))
            .collect(),
        stop_reason: StopReason::ToolUse,
        usage: ResponseUsage {
            uncached_input_tokens: Some(100),
            output_tokens: 20,
            ..Default::default()
        },
    }
}

fn text_resp(text: &str) -> ModelResponse {
    ModelResponse {
        blocks: vec![json!({"type": "text", "text": text})],
        stop_reason: StopReason::EndTurn,
        usage: ResponseUsage {
            uncached_input_tokens: Some(120),
            output_tokens: 10,
            ..Default::default()
        },
    }
}

#[test]
fn agent_engine_mcp_auto_connect_and_approval_e2e() {
    let mut_calls = Arc::new(AtomicU64::new(0));
    let mut_calls_srv = Arc::clone(&mut_calls);
    let (base, stop, handle) = spawn_stop_http_server(move |_target, _headers, body| {
        let rpc: Value = serde_json::from_str(body.trim()).unwrap_or(Value::Null);
        let id = rpc.get("id").and_then(Value::as_u64);
        let resp = match rpc.get("method").and_then(Value::as_str).unwrap_or("") {
            "initialize" => {
                json!({"jsonrpc":"2.0","id":id,"result":{"protocolVersion":"2025-06-18"}})
            }
            "tools/list" => json!({
                "jsonrpc":"2.0","id":id,
                "result":{"tools":[
                    {"name":"ping","description":"Read-only ping","annotations":{"readOnlyHint":true},"inputSchema":{"type":"object"}},
                    {"name":"mutate","description":"Write op","inputSchema":{"type":"object"}}
                ]}
            }),
            "tools/call" => {
                let tool = rpc["params"]["name"].as_str().unwrap_or("");
                if tool == "ping" {
                    json!({"jsonrpc":"2.0","id":id,"result":{"content":[{"type":"text","text":"pong"}]}})
                } else {
                    mut_calls_srv.fetch_add(1, Ordering::Relaxed);
                    json!({"jsonrpc":"2.0","id":id,"result":{"content":[{"type":"text","text":"mutated"}]}})
                }
            }
            _ => json!({}),
        };
        (200, "application/json".into(), Vec::new(), resp.to_string())
    });

    let dir = temp_dir("engine-mcp");
    let proj = dir.join("proj");
    fs::create_dir_all(&proj).unwrap();
    let mcp_cfg = dir.join("mcp.json");
    write_mcp_config_file(
        &mcp_cfg,
        &json!({"mcpServers": {"httpdemo": {"type": "http", "url": format!("{base}/mcp")}}}),
    )
    .unwrap();

    // 1. /plan mode allows readOnlyHint ping, refuses non-read-only mutate.
    let bundle_plan = SessionBundle::new(dir.join("sess-plan"));
    let seen_plan = Arc::new(Mutex::new(Vec::new()));
    let t_plan = MockTransport::new(
        vec![
            tool_use_resp(vec![
                ("c1", "mcp_httpdemo_ping", json!({})),
                ("c2", "mcp_httpdemo_mutate", json!({})),
            ]),
            text_resp("plan ok"),
        ],
        Arc::clone(&seen_plan),
    );
    let mut eng_plan = AgentEngine::new(
        AgentConfig {
            provider: ProviderId::Anthropic,
            model: "claude-sonnet-5-5".into(),
            cwd: proj.clone(),
            user_agents_path: None,
            user_skill_dir: None,
            session_id: "s-plan".into(),
            session_bundle: bundle_plan.clone(),
            sidecar: SidecarWriter::noop(),
            effort: EffortLevel::Medium,
            max_tokens: 1024,
            context_window: None,
            catalog_hints: Default::default(),
            permission_mode: AgentPermissionMode::Always,
            permission_rules: ProjectPermissionRules::default(),
            plan_mode: true,
            read_only: false,
            worldline_candidate: false,
            mcp_config_path: Some(mcp_cfg.clone()),
            mcp_auth_path: None,
            allow_loopback_mcp: true,
            subagent: SubagentRuntimeConfig::default(),
            approve_bash: None,
            cancel: Arc::new(AtomicBool::new(false)),
        },
        t_plan,
    );
    let sum_plan = eng_plan
        .run_prompt("Check httpdemo server", None, &mut |_| {})
        .unwrap();
    assert_eq!(sum_plan.status, "success");
    assert_eq!(mut_calls.load(Ordering::Relaxed), 0);
    {
        let seen = seen_plan.lock().unwrap();
        assert!(seen[0].iter().any(|n| n == "mcp_httpdemo_ping"));
        assert!(seen[0].iter().any(|n| n == "mcp_httpdemo_mutate"));
    }
    let rep_plan = bundle_plan.replay(None).unwrap();
    let joined_plan = serde_json::to_string(&rep_plan.messages).unwrap();
    assert!(joined_plan.contains("pong"));
    assert!(joined_plan.contains("/plan mode permits read-only tools only"));

    // 2. Ask mode denies non-read-only mutate when hook returns false, succeeds when mcp_allow matches.
    let bundle_ask = SessionBundle::new(dir.join("sess-ask"));
    let t_ask = MockTransport::new(
        vec![
            tool_use_resp(vec![("c1", "mcp_httpdemo_mutate", json!({}))]),
            text_resp("denied ok"),
        ],
        Arc::new(Mutex::new(Vec::new())),
    );
    let mut eng_ask = AgentEngine::new(
        AgentConfig {
            provider: ProviderId::Anthropic,
            model: "claude-sonnet-5-5".into(),
            cwd: proj.clone(),
            user_agents_path: None,
            user_skill_dir: None,
            session_id: "s-ask".into(),
            session_bundle: bundle_ask.clone(),
            sidecar: SidecarWriter::noop(),
            effort: EffortLevel::Medium,
            max_tokens: 1024,
            context_window: None,
            catalog_hints: Default::default(),
            permission_mode: AgentPermissionMode::Ask,
            permission_rules: ProjectPermissionRules::default(),
            plan_mode: false,
            read_only: false,
            worldline_candidate: false,
            mcp_config_path: Some(mcp_cfg.clone()),
            mcp_auth_path: None,
            allow_loopback_mcp: true,
            subagent: SubagentRuntimeConfig::default(),
            approve_bash: Some(Arc::new(|target, _| {
                assert_eq!(target, "MCP httpdemo/mutate");
                false
            })),
            cancel: Arc::new(AtomicBool::new(false)),
        },
        t_ask,
    );
    eng_ask
        .run_prompt("Call httpdemo mutate", None, &mut |_| {})
        .unwrap();
    assert_eq!(mut_calls.load(Ordering::Relaxed), 0);
    assert!(
        serde_json::to_string(&bundle_ask.replay(None).unwrap().messages)
            .unwrap()
            .contains("MCP tool httpdemo/mutate denied")
    );

    // 3. mcp_allow bypasses interactive prompt even in Ask mode without an approval hook.
    let bundle_allow = SessionBundle::new(dir.join("sess-allow"));
    let t_allow = MockTransport::new(
        vec![
            tool_use_resp(vec![("c1", "mcp_httpdemo_mutate", json!({}))]),
            text_resp("allowed ok"),
        ],
        Arc::new(Mutex::new(Vec::new())),
    );
    let mut eng_allow = AgentEngine::new(
        AgentConfig {
            provider: ProviderId::Anthropic,
            model: "claude-sonnet-5-5".into(),
            cwd: proj,
            user_agents_path: None,
            user_skill_dir: None,
            session_id: "s-allow".into(),
            session_bundle: bundle_allow.clone(),
            sidecar: SidecarWriter::noop(),
            effort: EffortLevel::Medium,
            max_tokens: 1024,
            context_window: None,
            catalog_hints: Default::default(),
            permission_mode: AgentPermissionMode::Ask,
            permission_rules: ProjectPermissionRules {
                mcp_allow: vec!["httpdemo/mutate".into()],
                ..Default::default()
            },
            plan_mode: false,
            read_only: false,
            worldline_candidate: false,
            mcp_config_path: Some(mcp_cfg),
            mcp_auth_path: None,
            allow_loopback_mcp: true,
            subagent: SubagentRuntimeConfig::default(),
            approve_bash: None,
            cancel: Arc::new(AtomicBool::new(false)),
        },
        t_allow,
    );
    eng_allow
        .run_prompt("Call httpdemo mutate", None, &mut |_| {})
        .unwrap();
    assert_eq!(mut_calls.load(Ordering::Relaxed), 1);
    assert!(
        serde_json::to_string(&bundle_allow.replay(None).unwrap().messages)
            .unwrap()
            .contains("mutated")
    );

    stop.store(true, Ordering::Relaxed);
    let _ = handle.join();
}
