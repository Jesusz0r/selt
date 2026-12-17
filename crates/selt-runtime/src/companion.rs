//! Opt-in Remote Companion HTTP + SSE server (`v0.1.80:electron/companion-server.ts`).
//!
//! Security invariants:
//! - Opt-in (disabled by default); binds `127.0.0.1` (loopback) or Tailscale CGNAT fallback.
//! - Single-use 2-minute pairing codes rate-limited to 5 failed attempts / 5 min.
//! - 256-bit random session tokens kept strictly in memory (never written to disk),
//!   delivered via `HttpOnly; SameSite=Strict` cookies and checked in constant time.
//! - Strict `Origin` validation on all `POST` requests, `X-Frame-Options: DENY`,
//!   and `Content-Security-Policy`. Never exposes raw PTY, sidecars, leases, or files.

use std::collections::{BTreeMap, VecDeque};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

pub const COMPANION_PAIRING_TTL_MS: u64 = 2 * 60_000;
pub const COMPANION_PAIR_RATE_WINDOW_MS: u64 = 5 * 60_000;
pub const COMPANION_PAIR_RATE_LIMIT: usize = 5;
pub const COMPANION_MAX_SESSIONS: usize = 32;
pub const COMPANION_MAX_BODY_BYTES: usize = 16 * 1024;
pub const COMPANION_MAX_PROMPT_CHARS: usize = 8 * 1024;
pub const COMPANION_MAX_CONCURRENT_CONNECTIONS: usize = 64;

const COMPANION_MAX_REQUEST_LINE_BYTES: usize = 4 * 1024;
const COMPANION_MAX_HEADER_LINE_BYTES: usize = 8 * 1024;
const COMPANION_MAX_TOTAL_HEADER_BYTES: usize = 32 * 1024;
const COMPANION_MAX_HEADERS: usize = 64;

const COOKIE_NAME: &str = "selt_companion";
const PAIRING_ALPHABET: &[u8] = b"ABCDEFGHJKLMNPQRSTUVWXYZ23456789";

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CompanionBindMode {
    #[default]
    Loopback,
    Tailscale,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CompanionPairingInfo {
    pub code: String,
    pub expires_at_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CompanionStatus {
    pub running: bool,
    pub bind_mode: CompanionBindMode,
    pub url: Option<String>,
    pub active_sessions: usize,
    pub pairing: Option<CompanionPairingInfo>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CompanionProjectBrief {
    pub project_id: String,
    pub name: String,
    pub working: usize,
    pub attention_count: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CompanionTerminalBrief {
    pub terminal_id: String,
    pub project_name: String,
    pub kind: String,
    pub state: String,
    pub reason: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CompanionApprovalItem {
    pub request_id: String,
    pub run_id: String,
    pub command: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CompanionAttentionPayload {
    pub generated_at_ms: u64,
    pub projects: Vec<CompanionProjectBrief>,
    pub terminals: Vec<CompanionTerminalBrief>,
    pub approvals: Vec<CompanionApprovalItem>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CompanionCommand {
    SendPrompt { terminal_id: String, text: String },
    ResolveApproval { request_id: String, approved: bool },
}

struct CompanionShared {
    bind_mode: CompanionBindMode,
    url: String,
    pairing: Option<CompanionPairingInfo>,
    sessions: VecDeque<String>,
    failed_pair_attempts: VecDeque<u64>,
    attention: CompanionAttentionPayload,
    attention_seq: u64,
}

pub struct CompanionServer {
    addr: SocketAddr,
    shared: Arc<Mutex<CompanionShared>>,
    stop: Arc<AtomicBool>,
    cmd_rx: mpsc::Receiver<CompanionCommand>,
}

impl CompanionServer {
    pub fn start(bind_mode: CompanionBindMode, port: u16) -> Result<Self, String> {
        let host = resolve_bind_ip(bind_mode);
        let listener = TcpListener::bind((host.as_str(), port))
            .map_err(|e| format!("companion bind {host}:{port} failed: {e}"))?;
        let addr = listener.local_addr().map_err(|e| e.to_string())?;
        let url = format!("http://{}:{}", addr.ip(), addr.port());

        let shared = Arc::new(Mutex::new(CompanionShared {
            bind_mode,
            url,
            pairing: None,
            sessions: VecDeque::new(),
            failed_pair_attempts: VecDeque::new(),
            attention: CompanionAttentionPayload::default(),
            attention_seq: 1,
        }));
        let stop = Arc::new(AtomicBool::new(false));
        let (cmd_tx, cmd_rx) = mpsc::channel();

        let shared_bg = Arc::clone(&shared);
        let stop_bg = Arc::clone(&stop);
        let active_conns = Arc::new(AtomicUsize::new(0));
        std::thread::spawn(move || {
            for incoming in listener.incoming() {
                if stop_bg.load(Ordering::Acquire) {
                    break;
                }
                let Ok(mut stream) = incoming else {
                    continue;
                };
                let Some(permit) = ConnectionPermit::try_acquire(
                    &active_conns,
                    COMPANION_MAX_CONCURRENT_CONNECTIONS,
                ) else {
                    let _ = stream.set_write_timeout(Some(Duration::from_millis(200)));
                    write_json(
                        &mut stream,
                        503,
                        "Service Unavailable",
                        &[],
                        &json!({ "error": "too many concurrent connections" }),
                    );
                    continue;
                };
                let s = Arc::clone(&shared_bg);
                let tx = cmd_tx.clone();
                let st = Arc::clone(&stop_bg);
                let _ = std::thread::Builder::new()
                    .name("selt-companion-conn".into())
                    .spawn(move || {
                        let _permit = permit;
                        handle_connection(stream, s, tx, st);
                    });
            }
        });

        Ok(Self {
            addr,
            shared,
            stop,
            cmd_rx,
        })
    }

    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    pub fn url(&self) -> String {
        self.shared
            .lock()
            .map(|g| g.url.clone())
            .unwrap_or_default()
    }

    pub fn generate_pairing_code(&self) -> CompanionPairingInfo {
        let now = now_ms();
        let bytes = Uuid::new_v4().into_bytes();
        let mut raw = String::with_capacity(9);
        for (idx, &b) in bytes.iter().take(8).enumerate() {
            if idx == 4 {
                raw.push('-');
            }
            let ch = PAIRING_ALPHABET[(b as usize) % PAIRING_ALPHABET.len()] as char;
            raw.push(ch);
        }
        let info = CompanionPairingInfo {
            code: raw,
            expires_at_ms: now + COMPANION_PAIRING_TTL_MS,
        };
        if let Ok(mut g) = self.shared.lock() {
            g.pairing = Some(info.clone());
        }
        info
    }

    pub fn revoke_all_sessions(&self) -> usize {
        if let Ok(mut g) = self.shared.lock() {
            let n = g.sessions.len();
            g.sessions.clear();
            g.pairing = None;
            n
        } else {
            0
        }
    }

    pub fn update_attention(&self, payload: CompanionAttentionPayload) {
        if let Ok(mut g) = self.shared.lock() {
            let content_changed = g.attention.projects != payload.projects
                || g.attention.terminals != payload.terminals
                || g.attention.approvals != payload.approvals;
            if content_changed {
                g.attention = payload;
                g.attention_seq = g.attention_seq.wrapping_add(1);
            }
        }
    }

    pub fn status(&self) -> CompanionStatus {
        let now = now_ms();
        let Ok(mut g) = self.shared.lock() else {
            return CompanionStatus::default();
        };
        if g.pairing.as_ref().is_some_and(|p| p.expires_at_ms <= now) {
            g.pairing = None;
        }
        CompanionStatus {
            running: !self.stop.load(Ordering::Acquire),
            bind_mode: g.bind_mode,
            url: Some(g.url.clone()),
            active_sessions: g.sessions.len(),
            pairing: g.pairing.clone(),
        }
    }

    pub fn drain_commands(&self) -> Vec<CompanionCommand> {
        let mut out = Vec::new();
        while let Ok(cmd) = self.cmd_rx.try_recv() {
            out.push(cmd);
        }
        out
    }

    pub fn stop(&self) {
        self.stop.store(true, Ordering::Release);
        let _ = TcpStream::connect_timeout(&self.addr, Duration::from_millis(100));
    }
}

impl Drop for CompanionServer {
    fn drop(&mut self) {
        self.stop();
    }
}

fn resolve_bind_ip(mode: CompanionBindMode) -> String {
    match mode {
        CompanionBindMode::Loopback => "127.0.0.1".to_string(),
        CompanionBindMode::Tailscale => {
            if let Ok(env_ip) = std::env::var("SELT_TAILSCALE_IP")
                && is_tailscale_cgnat_ipv4(env_ip.trim())
            {
                return env_ip.trim().to_string();
            }
            if let Ok(output) = std::process::Command::new("tailscale")
                .args(["ip", "-4"])
                .output()
                && output.status.success()
                && let Ok(stdout) = String::from_utf8(output.stdout)
                && let Some(first) = stdout.lines().map(str::trim).find(|l| !l.is_empty())
                && is_tailscale_cgnat_ipv4(first)
            {
                return first.to_string();
            }
            "127.0.0.1".to_string()
        }
    }
}

pub fn is_tailscale_cgnat_ipv4(ip: &str) -> bool {
    let Ok(addr) = ip.parse::<std::net::Ipv4Addr>() else {
        return false;
    };
    let [a, b, _, _] = addr.octets();
    a == 100 && (64..=127).contains(&b)
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

fn mint_session_token() -> String {
    format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple())
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

struct ConnectionPermit {
    counter: Arc<AtomicUsize>,
}

impl ConnectionPermit {
    fn try_acquire(counter: &Arc<AtomicUsize>, max: usize) -> Option<Self> {
        let mut cur = counter.load(Ordering::Acquire);
        loop {
            if cur >= max {
                return None;
            }
            match counter.compare_exchange_weak(cur, cur + 1, Ordering::AcqRel, Ordering::Acquire) {
                Ok(_) => {
                    return Some(Self {
                        counter: Arc::clone(counter),
                    });
                }
                Err(actual) => cur = actual,
            }
        }
    }
}

impl Drop for ConnectionPermit {
    fn drop(&mut self) {
        self.counter.fetch_sub(1, Ordering::AcqRel);
    }
}

struct HttpRequest {
    method: String,
    path: String,
    headers: BTreeMap<String, String>,
    body: Vec<u8>,
}

enum HttpReadOutcome {
    Request(HttpRequest),
    BadRequest(&'static str),
    PayloadTooLarge,
    HeaderTooLarge,
    EofOrInvalid,
}

enum LineReadOutcome {
    Line(String),
    Eof,
    TooLong,
    Error,
}

fn read_bounded_line<R: BufRead>(reader: &mut R, max_bytes: usize) -> LineReadOutcome {
    let mut buf = Vec::with_capacity(max_bytes.min(256));
    let mut limited = reader.take((max_bytes + 1) as u64);
    match limited.read_until(b'\n', &mut buf) {
        Ok(0) => LineReadOutcome::Eof,
        Ok(_) => {
            if buf.len() > max_bytes {
                return LineReadOutcome::TooLong;
            }
            match String::from_utf8(buf) {
                Ok(s) => LineReadOutcome::Line(s),
                Err(_) => LineReadOutcome::Error,
            }
        }
        Err(_) => LineReadOutcome::Error,
    }
}

fn read_http_request(stream: &mut TcpStream) -> HttpReadOutcome {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
    let Ok(cloned) = stream.try_clone() else {
        return HttpReadOutcome::EofOrInvalid;
    };
    let mut reader = BufReader::new(cloned);
    let request_line = match read_bounded_line(&mut reader, COMPANION_MAX_REQUEST_LINE_BYTES) {
        LineReadOutcome::Line(s) => s,
        LineReadOutcome::TooLong => return HttpReadOutcome::HeaderTooLarge,
        LineReadOutcome::Eof | LineReadOutcome::Error => return HttpReadOutcome::EofOrInvalid,
    };
    let mut total_head_bytes = request_line.len();
    let mut parts = request_line.split_whitespace();
    let Some(method) = parts.next().map(str::to_string) else {
        return HttpReadOutcome::EofOrInvalid;
    };
    let Some(raw_target) = parts.next() else {
        return HttpReadOutcome::EofOrInvalid;
    };
    let path = raw_target.split('?').next().unwrap_or("/").to_string();

    let mut headers = BTreeMap::new();
    let mut saw_end = false;
    for _ in 0..=COMPANION_MAX_HEADERS {
        let remaining = COMPANION_MAX_TOTAL_HEADER_BYTES.saturating_sub(total_head_bytes);
        if remaining == 0 {
            return HttpReadOutcome::HeaderTooLarge;
        }
        let line_limit = COMPANION_MAX_HEADER_LINE_BYTES.min(remaining);
        let line = match read_bounded_line(&mut reader, line_limit) {
            LineReadOutcome::Line(s) => s,
            LineReadOutcome::TooLong => return HttpReadOutcome::HeaderTooLarge,
            LineReadOutcome::Eof => {
                saw_end = true;
                break;
            }
            LineReadOutcome::Error => return HttpReadOutcome::EofOrInvalid,
        };
        total_head_bytes = total_head_bytes.saturating_add(line.len());
        let trimmed = line.trim();
        if trimmed.is_empty() {
            saw_end = true;
            break;
        }
        if headers.len() >= COMPANION_MAX_HEADERS {
            return HttpReadOutcome::HeaderTooLarge;
        }
        if let Some((k, v)) = trimmed.split_once(':') {
            let key = k.trim().to_ascii_lowercase();
            let val = v.trim().to_string();
            if key == "content-length" && headers.contains_key(&key) {
                return HttpReadOutcome::BadRequest("duplicate Content-Length header");
            }
            headers.insert(key, val);
        }
    }
    if !saw_end {
        return HttpReadOutcome::HeaderTooLarge;
    }

    let content_len = match headers.get("content-length") {
        None => 0usize,
        Some(raw) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() || !trimmed.bytes().all(|b| b.is_ascii_digit()) {
                return HttpReadOutcome::BadRequest("invalid Content-Length header");
            }
            match trimmed.parse::<usize>() {
                Ok(len) => len,
                Err(_) => return HttpReadOutcome::PayloadTooLarge,
            }
        }
    };
    if content_len > COMPANION_MAX_BODY_BYTES {
        return HttpReadOutcome::PayloadTooLarge;
    }
    let mut body = vec![0u8; content_len];
    if content_len > 0 && reader.read_exact(&mut body).is_err() {
        return HttpReadOutcome::EofOrInvalid;
    }
    HttpReadOutcome::Request(HttpRequest {
        method,
        path,
        headers,
        body,
    })
}

fn extract_cookie(headers: &BTreeMap<String, String>) -> Option<String> {
    let raw = headers.get("cookie")?;
    for pair in raw.split(';') {
        if let Some((k, v)) = pair.trim().split_once('=')
            && k.trim() == COOKIE_NAME
        {
            return Some(v.trim().to_string());
        }
    }
    None
}

fn is_valid_post_origin(headers: &BTreeMap<String, String>, expected_url: &str) -> bool {
    let Some(origin) = headers.get("origin") else {
        return false;
    };
    let clean_origin = origin.trim_end_matches('/');
    let clean_expected = expected_url.trim_end_matches('/');
    if clean_origin == clean_expected {
        return true;
    }
    if let Some(port) = clean_expected.strip_prefix("http://127.0.0.1:")
        && clean_origin == format!("http://localhost:{port}")
    {
        return true;
    }
    false
}

fn is_authenticated(shared: &CompanionShared, headers: &BTreeMap<String, String>) -> bool {
    let Some(token) = extract_cookie(headers) else {
        return false;
    };
    shared
        .sessions
        .iter()
        .any(|stored| constant_time_eq(stored.as_bytes(), token.as_bytes()))
}

fn write_response(
    stream: &mut TcpStream,
    status: u16,
    reason: &str,
    content_type: &str,
    extra_headers: &[(&str, &str)],
    body: &[u8],
) {
    let mut head = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nX-Frame-Options: DENY\r\nX-Content-Type-Options: nosniff\r\nContent-Security-Policy: default-src 'self'; style-src 'self' 'unsafe-inline'; script-src 'self'\r\nConnection: close\r\n",
        body.len()
    );
    for (k, v) in extra_headers {
        head.push_str(&format!("{k}: {v}\r\n"));
    }
    head.push_str("\r\n");
    let _ = stream.write_all(head.as_bytes());
    let _ = stream.write_all(body);
    let _ = stream.flush();
}

fn write_json(
    stream: &mut TcpStream,
    status: u16,
    reason: &str,
    extra: &[(&str, &str)],
    val: &Value,
) {
    let body = serde_json::to_vec(val).unwrap_or_default();
    write_response(stream, status, reason, "application/json", extra, &body);
}

fn handle_connection(
    mut stream: TcpStream,
    shared: Arc<Mutex<CompanionShared>>,
    cmd_tx: mpsc::Sender<CompanionCommand>,
    stop: Arc<AtomicBool>,
) {
    let req = match read_http_request(&mut stream) {
        HttpReadOutcome::Request(req) => req,
        HttpReadOutcome::BadRequest(msg) => {
            write_json(
                &mut stream,
                400,
                "Bad Request",
                &[],
                &json!({ "error": msg }),
            );
            return;
        }
        HttpReadOutcome::PayloadTooLarge => {
            write_json(
                &mut stream,
                413,
                "Payload Too Large",
                &[],
                &json!({ "error": "request body exceeds 16 KiB limit" }),
            );
            return;
        }
        HttpReadOutcome::HeaderTooLarge => {
            write_json(
                &mut stream,
                431,
                "Request Header Fields Too Large",
                &[],
                &json!({ "error": "request line or headers exceed size limit" }),
            );
            return;
        }
        HttpReadOutcome::EofOrInvalid => return,
    };

    if req.method == "POST" {
        let expected_url = shared.lock().map(|g| g.url.clone()).unwrap_or_default();
        if !is_valid_post_origin(&req.headers, &expected_url) {
            write_json(
                &mut stream,
                403,
                "Forbidden",
                &[],
                &json!({ "error": "invalid Origin header" }),
            );
            return;
        }
    }

    match (req.method.as_str(), req.path.as_str()) {
        ("GET", "/" | "/index.html") => {
            write_response(
                &mut stream,
                200,
                "OK",
                "text/html; charset=utf-8",
                &[],
                COMPANION_INDEX_HTML.as_bytes(),
            );
        }
        ("GET", "/app.js") => {
            write_response(
                &mut stream,
                200,
                "OK",
                "application/javascript; charset=utf-8",
                &[],
                COMPANION_APP_JS.as_bytes(),
            );
        }
        ("POST", "/api/pair") => handle_pair(&mut stream, &shared, &req.body),
        ("POST", "/api/logout") => {
            if let Some(tok) = extract_cookie(&req.headers)
                && let Ok(mut g) = shared.lock()
            {
                g.sessions
                    .retain(|s| !constant_time_eq(s.as_bytes(), tok.as_bytes()));
            }
            let clear = format!("{COOKIE_NAME}=; HttpOnly; SameSite=Strict; Path=/; Max-Age=0");
            write_json(
                &mut stream,
                200,
                "OK",
                &[("Set-Cookie", &clear)],
                &json!({ "ok": true }),
            );
        }
        ("GET", "/api/attention") => {
            let payload = {
                let Ok(g) = shared.lock() else {
                    return;
                };
                if !is_authenticated(&g, &req.headers) {
                    None
                } else {
                    Some(serde_json::to_value(&g.attention).unwrap_or_else(|_| json!({})))
                }
            };
            let Some(payload) = payload else {
                write_json(
                    &mut stream,
                    401,
                    "Unauthorized",
                    &[],
                    &json!({ "error": "pairing required" }),
                );
                return;
            };
            write_json(&mut stream, 200, "OK", &[], &payload);
        }
        ("GET", "/api/events") => {
            let token = extract_cookie(&req.headers);
            let authed = shared
                .lock()
                .map(|g| is_authenticated(&g, &req.headers))
                .unwrap_or(false);
            if !authed {
                write_json(
                    &mut stream,
                    401,
                    "Unauthorized",
                    &[],
                    &json!({ "error": "pairing required" }),
                );
                return;
            }
            handle_sse(&mut stream, &shared, &stop, token.as_deref().unwrap_or(""));
        }
        ("POST", "/api/prompt") => {
            let authed = shared
                .lock()
                .map(|g| is_authenticated(&g, &req.headers))
                .unwrap_or(false);
            if !authed {
                write_json(
                    &mut stream,
                    401,
                    "Unauthorized",
                    &[],
                    &json!({ "error": "pairing required" }),
                );
                return;
            }
            let Ok(val) = serde_json::from_slice::<Value>(&req.body) else {
                write_json(
                    &mut stream,
                    400,
                    "Bad Request",
                    &[],
                    &json!({ "error": "invalid JSON" }),
                );
                return;
            };
            let tid = val
                .get("terminalId")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_string();
            let text = val
                .get("text")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_string();
            if text.is_empty() || text.chars().count() > COMPANION_MAX_PROMPT_CHARS {
                write_json(
                    &mut stream,
                    400,
                    "Bad Request",
                    &[],
                    &json!({ "error": "prompt text empty or exceeds 8192 chars" }),
                );
                return;
            }
            let _ = cmd_tx.send(CompanionCommand::SendPrompt {
                terminal_id: tid,
                text,
            });
            write_json(&mut stream, 200, "OK", &[], &json!({ "ok": true }));
        }
        ("POST", "/api/approval") => {
            let authed = shared
                .lock()
                .map(|g| is_authenticated(&g, &req.headers))
                .unwrap_or(false);
            if !authed {
                write_json(
                    &mut stream,
                    401,
                    "Unauthorized",
                    &[],
                    &json!({ "error": "pairing required" }),
                );
                return;
            }
            let Ok(val) = serde_json::from_slice::<Value>(&req.body) else {
                write_json(
                    &mut stream,
                    400,
                    "Bad Request",
                    &[],
                    &json!({ "error": "invalid JSON" }),
                );
                return;
            };
            let request_id = val
                .get("requestId")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_string();
            let approved = val
                .get("approved")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            if request_id.is_empty() {
                write_json(
                    &mut stream,
                    400,
                    "Bad Request",
                    &[],
                    &json!({ "error": "requestId required" }),
                );
                return;
            }
            let _ = cmd_tx.send(CompanionCommand::ResolveApproval {
                request_id,
                approved,
            });
            write_json(&mut stream, 200, "OK", &[], &json!({ "ok": true }));
        }
        _ => {
            write_json(
                &mut stream,
                404,
                "Not Found",
                &[],
                &json!({ "error": "not found" }),
            );
        }
    }
}

fn handle_pair(stream: &mut TcpStream, shared: &Arc<Mutex<CompanionShared>>, body: &[u8]) {
    let now = now_ms();
    let Ok(val) = serde_json::from_slice::<Value>(body) else {
        write_json(
            stream,
            400,
            "Bad Request",
            &[],
            &json!({ "error": "invalid JSON" }),
        );
        return;
    };
    let supplied = val
        .get("code")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_ascii_uppercase();

    enum PairOutcome {
        RateLimited,
        Invalid,
        Paired(String),
    }

    let outcome = {
        let Ok(mut g) = shared.lock() else {
            return;
        };
        while let Some(&ts) = g.failed_pair_attempts.front() {
            if now.saturating_sub(ts) > COMPANION_PAIR_RATE_WINDOW_MS {
                g.failed_pair_attempts.pop_front();
            } else {
                break;
            }
        }
        if g.failed_pair_attempts.len() >= COMPANION_PAIR_RATE_LIMIT {
            PairOutcome::RateLimited
        } else {
            let valid = g.pairing.as_ref().is_some_and(|p| {
                p.expires_at_ms > now && constant_time_eq(p.code.as_bytes(), supplied.as_bytes())
            });
            if !valid {
                g.failed_pair_attempts.push_back(now);
                PairOutcome::Invalid
            } else {
                // Single-use pairing code consumed immediately.
                g.pairing = None;
                let token = mint_session_token();
                if g.sessions.len() >= COMPANION_MAX_SESSIONS {
                    g.sessions.pop_front();
                }
                g.sessions.push_back(token.clone());
                PairOutcome::Paired(token)
            }
        }
    };

    match outcome {
        PairOutcome::RateLimited => {
            write_json(
                stream,
                429,
                "Too Many Requests",
                &[],
                &json!({ "error": "too many failed pairing attempts; retry in 5 minutes" }),
            );
        }
        PairOutcome::Invalid => {
            write_json(
                stream,
                401,
                "Unauthorized",
                &[],
                &json!({ "error": "invalid or expired pairing code" }),
            );
        }
        PairOutcome::Paired(token) => {
            let cookie = format!("{COOKIE_NAME}={token}; HttpOnly; SameSite=Strict; Path=/");
            write_json(
                stream,
                200,
                "OK",
                &[("Set-Cookie", &cookie)],
                &json!({ "ok": true }),
            );
        }
    }
}

fn handle_sse(
    stream: &mut TcpStream,
    shared: &Arc<Mutex<CompanionShared>>,
    stop: &Arc<AtomicBool>,
    session_token: &str,
) {
    let head = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-cache\r\nX-Frame-Options: DENY\r\nConnection: keep-alive\r\n\r\n";
    let initial = shared.lock().ok().and_then(|g| {
        serde_json::to_string(&g.attention)
            .ok()
            .map(|d| (g.attention_seq, d))
    });
    let mut last_seq = initial.as_ref().map(|(seq, _)| *seq);
    let mut first_packet = String::from(head);
    if let Some((_, data)) = initial {
        first_packet.push_str("event: attention\ndata: ");
        first_packet.push_str(&data);
        first_packet.push_str("\n\n");
    }
    if stream.write_all(first_packet.as_bytes()).is_err() || stream.flush().is_err() {
        return;
    }
    let mut idle_ticks = 0u32;
    loop {
        if stop.load(Ordering::Acquire) {
            break;
        }
        let check = shared.lock().ok().map(|g| {
            let valid = g
                .sessions
                .iter()
                .any(|s| constant_time_eq(s.as_bytes(), session_token.as_bytes()));
            if !valid {
                return (false, None);
            }
            if Some(g.attention_seq) != last_seq {
                let seq = g.attention_seq;
                let data = serde_json::to_string(&g.attention).ok();
                (true, data.map(|d| (seq, d)))
            } else {
                (true, None)
            }
        });
        match check {
            Some((false, _)) | None => break,
            Some((true, Some((seq, data)))) => {
                last_seq = Some(seq);
                idle_ticks = 0;
                let frame = format!("event: attention\ndata: {data}\n\n");
                if stream.write_all(frame.as_bytes()).is_err() || stream.flush().is_err() {
                    break;
                }
            }
            Some((true, None)) => {
                idle_ticks = idle_ticks.saturating_add(1);
                if idle_ticks >= 60 {
                    idle_ticks = 0;
                    if stream.write_all(b": ping\n\n").is_err() || stream.flush().is_err() {
                        break;
                    }
                }
            }
        }
        std::thread::sleep(Duration::from_millis(250));
    }
}

const COMPANION_INDEX_HTML: &str = r#"<!doctype html>
<html lang="en"><head><meta charset="utf-8"><meta name="viewport" content="width=device-width,initial-scale=1">
<title>Selt Remote Companion</title>
<style>body{font-family:system-ui,sans-serif;background:#141518;color:#e6e8ec;max-width:680px;margin:24px auto;padding:0 16px}
.card{background:#1d1f24;border:1px solid #2c303a;border-radius:10px;padding:12px;margin:10px 0}
input,button{padding:8px 10px;border-radius:6px;border:1px solid #383e4c;background:#141518;color:#e6e8ec}
button{background:#3b82f6;border-color:#3b82f6;color:#fff;cursor:pointer}</style></head>
<body><h2>Selt Remote Companion</h2>
<div id="pair" class="card"><input id="code" placeholder="XXXX-XXXX"><button id="pair-btn">Pair</button><span id="msg"></span></div>
<div id="feed"></div>
<script src="/app.js"></script></body></html>"#;

const COMPANION_APP_JS: &str = r#"async function pair(){
const code=document.getElementById('code').value;
const r=await fetch('/api/pair',{method:'POST',headers:{'Content-Type':'application/json'},body:JSON.stringify({code})});
document.getElementById('msg').textContent=r.ok?' Paired!':' Failed';
if(r.ok)start();}
function renderFeed(d){
const feed=document.getElementById('feed');feed.replaceChildren();
const list=Array.isArray(d.terminals)?d.terminals:[];
if(!list.length){const c=document.createElement('div');c.className='card';c.textContent='No active terminals';feed.appendChild(c);return;}
for(const t of list){const c=document.createElement('div');c.className='card';const b=document.createElement('b');b.textContent=String(t.terminalId||'');c.appendChild(b);
c.appendChild(document.createTextNode(' ('+String(t.projectName||'')+') \u00b7 '+String(t.state||'')));feed.appendChild(c);}}
function start(){const es=new EventSource('/api/events');es.addEventListener('attention',e=>{try{renderFeed(JSON.parse(e.data));}catch(_){}});}
document.getElementById('pair-btn').addEventListener('click',pair);"#;
