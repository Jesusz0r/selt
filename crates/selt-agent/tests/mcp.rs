//! Phase 5 Block 5A MCP subsystem tests: config, presets, SSRF, tool normalization,
//! result bounding, slash command parsing, HTTP/SSE loopback server, and stdio server.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{Read as _, Write as _};
use std::net::TcpListener;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use selt_agent::mcp::client::{McpServerState, McpSession};
use selt_agent::mcp::command::{McpSlash, format_mcp_presets, format_mcp_status, parse_mcp_slash};
use selt_agent::mcp::config::{
    MAX_MCP_SERVERS, MCP_CATALOG, MCP_RESULT_BYTES, McpConfigEdit, McpServerConfig,
    apply_mcp_config_edit, find_mcp_preset, inspect_mcp_config, jail_mcp_cwd, mcp_http_url_error,
    parse_header_map, parse_mcp_config, read_mcp_config_file, write_mcp_config_file,
};
use selt_agent::mcp::tools::{mcp_tool_name, normalize_mcp_call_result, normalize_mcp_discovery};
use serde_json::{Value, json};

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
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let srv_handle = std::thread::spawn(move || {
        // Expect 4 requests: initialize, notifications/initialized, tools/list, tools/call (SSE)
        for _ in 0..4 {
            let Ok((mut stream, _)) = listener.accept() else {
                break;
            };
            let mut buf = [0u8; 8192];
            let n = stream.read(&mut buf).unwrap_or(0);
            let req = String::from_utf8_lossy(&buf[..n]);
            let body_str = req.split("\r\n\r\n").nth(1).unwrap_or("");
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
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: {ctype}\r\nMCP-Session-Id: sess-42\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                payload.len(),
                payload
            );
            let _ = stream.write_all(resp.as_bytes());
        }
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
                url: Some(format!("http://{addr}/mcp")),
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
    let _ = srv_handle.join();
}
