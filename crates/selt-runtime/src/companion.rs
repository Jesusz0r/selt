//! Opt-in Remote Companion HTTP + SSE server (`v0.1.80:electron/companion-server.ts`).
//!
//! Security invariants:
//! - Opt-in (disabled by default); binds `127.0.0.1` (loopback / Cloudflare Quick Tunnel)
//!   or Tailscale CGNAT IPv4.
//! - Single-use 2-minute pairing codes rate-limited to 5 failed attempts / 5 min.
//! - 256-bit random session tokens kept strictly in memory (never written to disk),
//!   delivered via `HttpOnly; SameSite=Strict` cookies (`; Secure` over HTTPS tunnels)
//!   and checked in constant time.
//! - Strict `Origin` validation on all `POST` requests (local origin or the exact active
//!   tunnel origin only), `X-Frame-Options: DENY`, and `Content-Security-Policy`.
//!   Never exposes raw PTY, sidecars, leases, or files.

use std::collections::{BTreeMap, VecDeque};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;

pub use selt_shared::preferences::CompanionBindMode;
use selt_shared::{constant_time_eq, now_ms};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

pub use crate::companion_tunnel::{
    CLOUDFLARED_VERSION, CompanionTunnelState, install_cloudflared, managed_cloudflared_path,
    resolve_cloudflared_bin,
};
use crate::companion_tunnel::{TunnelProcess, resolve_tailscale_bin};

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
    pub public_url: Option<String>,
    pub tunnel: CompanionTunnelState,
    pub active_sessions: usize,
    pub pairing: Option<CompanionPairingInfo>,
}

impl CompanionStatus {
    /// Returns the URL the user should open on their remote device:
    /// the HTTPS tunnel URL once ready in `Tunnel` mode, or the local/Tailscale URL otherwise.
    pub fn share_url(&self) -> Option<&str> {
        match self.bind_mode {
            CompanionBindMode::Tunnel => self.public_url.as_deref(),
            CompanionBindMode::Loopback | CompanionBindMode::Tailscale => self.url.as_deref(),
        }
    }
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
    #[serde(default)]
    pub title: String,
    pub project_name: String,
    pub kind: String,
    pub state: String,
    pub reason: Option<String>,
    #[serde(default)]
    pub recent_output: Option<String>,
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
    Interrupt { terminal_id: String },
    ResolveApproval { request_id: String, approved: bool },
}

struct CompanionShared {
    bind_mode: CompanionBindMode,
    url: String,
    public_url: Option<String>,
    tunnel: CompanionTunnelState,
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
    tunnel: Option<TunnelProcess>,
}

impl CompanionServer {
    pub fn start(bind_mode: CompanionBindMode, port: u16) -> Result<Self, String> {
        Self::start_with_options(bind_mode, port, None, None)
    }

    pub fn start_with_options(
        bind_mode: CompanionBindMode,
        port: u16,
        data_dir: Option<PathBuf>,
        wake: Option<Arc<dyn Fn() + Send + Sync>>,
    ) -> Result<Self, String> {
        let tunnel_bin = if bind_mode == CompanionBindMode::Tunnel {
            Some(resolve_cloudflared_bin(data_dir.as_deref()).ok_or_else(|| {
                "cloudflared is not installed. Use \"Install cloudflared\" below or run `brew install cloudflared`.".to_string()
            })?)
        } else {
            None
        };
        Self::start_internal(bind_mode, port, tunnel_bin, wake)
    }

    /// Start in `Tunnel` mode using an explicit `cloudflared` executable path.
    pub fn start_with_tunnel_bin(
        port: u16,
        cloudflared_bin: PathBuf,
        wake: Option<Arc<dyn Fn() + Send + Sync>>,
    ) -> Result<Self, String> {
        Self::start_internal(CompanionBindMode::Tunnel, port, Some(cloudflared_bin), wake)
    }

    fn start_internal(
        bind_mode: CompanionBindMode,
        port: u16,
        tunnel_bin: Option<PathBuf>,
        wake: Option<Arc<dyn Fn() + Send + Sync>>,
    ) -> Result<Self, String> {
        let host = resolve_bind_ip(bind_mode);
        let listener = TcpListener::bind((host.as_str(), port))
            .map_err(|e| format!("companion bind {host}:{port} failed: {e}"))?;
        let addr = listener.local_addr().map_err(|e| e.to_string())?;
        let url = format!("http://{}:{}", addr.ip(), addr.port());
        let initial_tunnel = if bind_mode == CompanionBindMode::Tunnel {
            CompanionTunnelState::Connecting
        } else {
            CompanionTunnelState::Off
        };

        let shared = Arc::new(Mutex::new(CompanionShared {
            bind_mode,
            url: url.clone(),
            public_url: None,
            tunnel: initial_tunnel,
            pairing: None,
            sessions: VecDeque::new(),
            failed_pair_attempts: VecDeque::new(),
            attention: CompanionAttentionPayload::default(),
            attention_seq: 1,
        }));
        let stop = Arc::new(AtomicBool::new(false));
        let (cmd_tx, cmd_rx) = mpsc::channel();

        let tunnel = if let Some(bin) = tunnel_bin {
            let shared_tunnel = Arc::clone(&shared);
            let wake_tunnel = wake.clone();
            Some(TunnelProcess::spawn(bin, url, move |next_state| {
                if let Ok(mut g) = shared_tunnel.lock() {
                    g.public_url = match &next_state {
                        CompanionTunnelState::Ready { public_url } => Some(public_url.clone()),
                        _ => None,
                    };
                    g.tunnel = next_state;
                }
                if let Some(ref w) = wake_tunnel {
                    w();
                }
            })?)
        } else {
            None
        };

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
            tunnel,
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

    pub fn public_url(&self) -> Option<String> {
        self.shared.lock().ok().and_then(|g| g.public_url.clone())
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
            public_url: g.public_url.clone(),
            tunnel: g.tunnel.clone(),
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
        if let Some(tunnel) = &self.tunnel {
            tunnel.stop();
        }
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
        CompanionBindMode::Loopback | CompanionBindMode::Tunnel => "127.0.0.1".to_string(),
        CompanionBindMode::Tailscale => {
            if let Ok(env_ip) = std::env::var("SELT_TAILSCALE_IP")
                && is_tailscale_cgnat_ipv4(env_ip.trim())
            {
                return env_ip.trim().to_string();
            }
            if let Some(ts_bin) = resolve_tailscale_bin()
                && let Ok(output) = std::process::Command::new(ts_bin)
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

fn mint_session_token() -> String {
    format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple())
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

fn is_valid_post_origin(
    headers: &BTreeMap<String, String>,
    expected_url: &str,
    allowed_public_origin: Option<&str>,
) -> bool {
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
    if let Some(pub_origin) = allowed_public_origin
        && clean_origin == pub_origin.trim_end_matches('/')
    {
        return true;
    }
    false
}

fn request_is_https(
    headers: &BTreeMap<String, String>,
    allowed_public_origin: Option<&str>,
) -> bool {
    if headers
        .get("x-forwarded-proto")
        .is_some_and(|v| v.trim().eq_ignore_ascii_case("https"))
    {
        return true;
    }
    allowed_public_origin.is_some_and(|pub_origin| {
        pub_origin.starts_with("https://")
            && headers
                .get("origin")
                .is_some_and(|o| o.trim_end_matches('/') == pub_origin.trim_end_matches('/'))
    })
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

    let (expected_url, allowed_public_origin) = shared
        .lock()
        .map(|g| (g.url.clone(), g.public_url.clone()))
        .unwrap_or_default();
    let secure_cookie = request_is_https(&req.headers, allowed_public_origin.as_deref());

    if req.method == "POST"
        && !is_valid_post_origin(
            &req.headers,
            &expected_url,
            allowed_public_origin.as_deref(),
        )
    {
        write_json(
            &mut stream,
            403,
            "Forbidden",
            &[],
            &json!({ "error": "invalid Origin header" }),
        );
        return;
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
        ("POST", "/api/pair") => handle_pair(&mut stream, &shared, &req.body, secure_cookie),
        ("POST", "/api/logout") => {
            if let Some(tok) = extract_cookie(&req.headers)
                && let Ok(mut g) = shared.lock()
            {
                g.sessions
                    .retain(|s| !constant_time_eq(s.as_bytes(), tok.as_bytes()));
            }
            let secure_attr = if secure_cookie { "; Secure" } else { "" };
            let clear = format!(
                "{COOKIE_NAME}=; HttpOnly; SameSite=Strict{secure_attr}; Path=/; Max-Age=0"
            );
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
        ("POST", "/api/interrupt") => {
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
            if tid.is_empty() {
                write_json(
                    &mut stream,
                    400,
                    "Bad Request",
                    &[],
                    &json!({ "error": "terminalId required" }),
                );
                return;
            }
            let _ = cmd_tx.send(CompanionCommand::Interrupt { terminal_id: tid });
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

fn handle_pair(
    stream: &mut TcpStream,
    shared: &Arc<Mutex<CompanionShared>>,
    body: &[u8],
    secure_cookie: bool,
) {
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
            let secure_attr = if secure_cookie { "; Secure" } else { "" };
            let cookie =
                format!("{COOKIE_NAME}={token}; HttpOnly; SameSite=Strict{secure_attr}; Path=/");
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
    let head = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-cache, no-transform\r\nX-Accel-Buffering: no\r\nX-Frame-Options: DENY\r\nConnection: keep-alive\r\n\r\n";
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
<style>
*{box-sizing:border-box}
body{font-family:system-ui,-apple-system,sans-serif;background:#111216;color:#e6e8ec;max-width:680px;margin:0 auto;padding:20px 16px 40px}
header{display:flex;align-items:center;justify-content:space-between;margin-bottom:16px}
h2{margin:0;font-size:18px;font-weight:600}
.muted{color:#949aa8;font-size:13px}
.card{background:#181a20;border:1px solid #282c36;border-radius:10px;padding:14px;margin:10px 0}
.row{display:flex;gap:8px;align-items:center;flex-wrap:wrap}
.between{justify-content:space-between}
.pill{font-size:11px;font-weight:600;padding:2px 8px;border-radius:999px;background:#262a34;color:#cbd2e1}
.pill.working{background:rgba(59,130,246,.18);color:#60a5fa}
.pill.attention{background:rgba(234,179,8,.18);color:#facc15}
.filter-bar{display:flex;gap:6px;overflow-x:auto;padding-bottom:4px;margin:8px 0 4px}
.filter-chip{font-size:12px;font-weight:500;padding:5px 10px;border-radius:999px;border:1px solid #2a2f3c;background:#181a20;color:#9ea5b4;white-space:nowrap}
.filter-chip.active{background:rgba(59,130,246,.18);border-color:rgba(59,130,246,.45);color:#93c5fd}
input,textarea{font:inherit;padding:9px 11px;border-radius:8px;border:1px solid #303645;background:#111216;color:#e6e8ec;width:100%}
textarea{min-height:64px;resize:vertical}
button{font:inherit;font-size:13px;font-weight:600;padding:8px 13px;border-radius:8px;border:1px solid #303645;background:#232732;color:#e6e8ec;cursor:pointer}
button.primary{background:#3b82f6;border-color:#3b82f6;color:#fff}
button.danger{background:rgba(239,68,68,.16);border-color:rgba(239,68,68,.4);color:#f87171}
button.small{font-size:12px;padding:5px 10px}
.hidden{display:none}
.code-row{display:flex;gap:8px}
.code-row input{flex:1;font-family:ui-monospace,monospace;text-transform:uppercase;letter-spacing:.08em}
.section-label{font-size:11px;font-weight:600;letter-spacing:.06em;color:#8a909e;margin:18px 0 6px}
pre{margin:8px 0 0;padding:10px 11px;background:#111216;border:1px solid #242834;border-radius:8px;font-family:ui-monospace,SFMono-Regular,Menlo,monospace;font-size:12px;line-height:1.45;overflow-x:auto;white-space:pre-wrap;word-break:break-word;color:#d2d7e2}
pre.output{max-height:240px;overflow-y:auto}
</style></head>
<body>
<header><h2>Selt Remote</h2><button id="logout-btn" class="hidden">Sign out</button></header>
<div id="pair" class="card">
  <div class="muted" style="margin-bottom:8px">Enter the single-use pairing code from Selt Settings → Remote.</div>
  <div class="code-row"><input id="code" placeholder="XXXX-XXXX" autocomplete="one-time-code"><button id="pair-btn" class="primary">Pair</button></div>
  <div id="msg" class="muted" style="margin-top:8px"></div>
</div>
<div id="approvals"></div>
<div id="filters"></div>
<div id="feed"></div>
<script src="/app.js"></script>
</body></html>"#;

const COMPANION_APP_JS: &str = r#"let es=null;
let lastData=null;
let selectedProject='__all__';
const drafts=new Map();
function showAuthed(ok){
  document.getElementById('pair').classList.toggle('hidden',ok);
  document.getElementById('logout-btn').classList.toggle('hidden',!ok);
}
async function pair(){
  const input=document.getElementById('code');
  const msg=document.getElementById('msg');
  const code=(input.value||'').trim();
  if(!code){msg.textContent='Enter a pairing code.';return;}
  msg.textContent='Pairing...';
  const r=await fetch('/api/pair',{method:'POST',headers:{'Content-Type':'application/json'},body:JSON.stringify({code})});
  if(r.ok){input.value='';msg.textContent='';showAuthed(true);start();}
  else{let err='Pairing failed.';try{const j=await r.json();if(j&&j.error)err=j.error;}catch(_){}msg.textContent=err;}
}
async function logout(){
  if(es){es.close();es=null;}
  lastData=null;
  selectedProject='__all__';
  drafts.clear();
  await fetch('/api/logout',{method:'POST'});
  document.getElementById('approvals').replaceChildren();
  document.getElementById('filters').replaceChildren();
  document.getElementById('feed').replaceChildren();
  showAuthed(false);
}
async function sendPrompt(tid,textarea,statusEl){
  const text=(textarea.value||'').trim();
  if(!text)return;
  statusEl.textContent='Sending...';
  const r=await fetch('/api/prompt',{method:'POST',headers:{'Content-Type':'application/json'},body:JSON.stringify({terminalId:tid,text})});
  if(r.ok){textarea.value='';drafts.delete(tid);statusEl.textContent='Sent.';}
  else{statusEl.textContent='Failed to send.';}
}
async function interruptSession(tid,btn,statusEl){
  btn.disabled=true;
  statusEl.textContent='Stopping...';
  const r=await fetch('/api/interrupt',{method:'POST',headers:{'Content-Type':'application/json'},body:JSON.stringify({terminalId:tid})});
  statusEl.textContent=r.ok?'Interrupt sent.':'Failed to stop.';
  btn.disabled=false;
}
async function resolveApproval(reqId,approved,btn){
  btn.disabled=true;
  await fetch('/api/approval',{method:'POST',headers:{'Content-Type':'application/json'},body:JSON.stringify({requestId:reqId,approved})});
}
function renderApprovals(list){
  const root=document.getElementById('approvals');
  root.replaceChildren();
  if(!Array.isArray(list)||!list.length)return;
  const h=document.createElement('div');h.className='section-label';h.textContent='APPROVALS';root.appendChild(h);
  for(const a of list){
    const c=document.createElement('div');c.className='card';
    const cmd=document.createElement('pre');cmd.textContent=String(a.command||'');c.appendChild(cmd);
    const bar=document.createElement('div');bar.className='row';bar.style.marginTop='10px';
    const ok=document.createElement('button');ok.className='primary';ok.textContent='Approve';
    ok.addEventListener('click',()=>resolveApproval(a.requestId,true,ok));
    const no=document.createElement('button');no.className='danger';no.textContent='Deny';
    no.addEventListener('click',()=>resolveApproval(a.requestId,false,no));
    bar.appendChild(ok);bar.appendChild(no);c.appendChild(bar);root.appendChild(c);
  }
}
function renderFilters(list){
  const root=document.getElementById('filters');
  root.replaceChildren();
  const names=[];
  for(const t of list){const p=String(t.projectName||'General');if(!names.includes(p))names.push(p);}
  if(names.length<=1){selectedProject='__all__';return;}
  if(selectedProject!=='__all__'&&!names.includes(selectedProject))selectedProject='__all__';
  const bar=document.createElement('div');bar.className='filter-bar';
  const addChip=(val,label)=>{
    const btn=document.createElement('button');
    btn.className='filter-chip'+(selectedProject===val?' active':'');
    btn.textContent=label;
    btn.addEventListener('click',()=>{selectedProject=val;if(lastData)renderFeed(lastData);});
    bar.appendChild(btn);
  };
  addChip('__all__','All ('+list.length+')');
  for(const name of names){addChip(name,name);}
  root.appendChild(bar);
}
function renderFeed(d){
  lastData=d;
  const activeTid=document.activeElement&&document.activeElement.dataset?document.activeElement.dataset.tid:null;
  renderApprovals(d.approvals);
  const all=Array.isArray(d.terminals)?d.terminals:[];
  renderFilters(all);
  const list=selectedProject==='__all__'?all:all.filter(t=>String(t.projectName||'General')===selectedProject);
  const feed=document.getElementById('feed');feed.replaceChildren();
  const h=document.createElement('div');h.className='section-label';h.textContent='SESSIONS';feed.appendChild(h);
  if(!list.length){const c=document.createElement('div');c.className='card muted';c.textContent='No active sessions.';feed.appendChild(c);return;}
  let refocus=null;
  for(const t of list){
    const c=document.createElement('div');c.className='card';
    const top=document.createElement('div');top.className='row between';
    const title=document.createElement('div');
    const b=document.createElement('b');b.textContent=String(t.title||t.projectName||'Agent');title.appendChild(b);
    title.appendChild(document.createTextNode(' \u00b7 '+String(t.projectName||'General')+' \u00b7 '+String(t.kind||'agent')));
    const pill=document.createElement('span');
    const st=String(t.state||'idle');
    pill.className='pill'+(st==='working'?' working':(st==='waiting'||st==='blocked'||st==='attention'?' attention':''));
    pill.textContent=st;
    top.appendChild(title);top.appendChild(pill);c.appendChild(top);
    if(t.reason){const r=document.createElement('div');r.className='muted';r.style.marginTop='6px';r.textContent=String(t.reason);c.appendChild(r);}
    if(t.recentOutput){
      const out=document.createElement('pre');out.className='output';out.textContent=String(t.recentOutput);
      c.appendChild(out);
      out.scrollTop=out.scrollHeight;
    }
    if(t.kind!=='shell'){
      const box=document.createElement('div');box.style.marginTop='10px';
      const ta=document.createElement('textarea');ta.placeholder='Send prompt to this agent...';ta.dataset.tid=t.terminalId;
      ta.value=drafts.get(t.terminalId)||'';
      ta.addEventListener('input',()=>drafts.set(t.terminalId,ta.value));
      if(activeTid&&activeTid===t.terminalId)refocus=ta;
      const bar=document.createElement('div');bar.className='row between';bar.style.marginTop='6px';
      const stEl=document.createElement('span');stEl.className='muted';
      const actions=document.createElement('div');actions.className='row';
      if(st==='working'||st==='waiting'){
        const stopBtn=document.createElement('button');stopBtn.className='danger small';stopBtn.textContent='Stop';
        stopBtn.addEventListener('click',()=>interruptSession(t.terminalId,stopBtn,stEl));
        actions.appendChild(stopBtn);
      }
      const btn=document.createElement('button');btn.className='primary';btn.textContent='Send prompt';
      btn.addEventListener('click',()=>sendPrompt(t.terminalId,ta,stEl));
      actions.appendChild(btn);
      bar.appendChild(stEl);bar.appendChild(actions);box.appendChild(ta);box.appendChild(bar);c.appendChild(box);
    }
    feed.appendChild(c);
  }
  if(refocus){refocus.focus();refocus.selectionStart=refocus.selectionEnd=refocus.value.length;}
}
function start(){
  if(es){es.close();es=null;}
  es=new EventSource('/api/events');
  es.addEventListener('attention',e=>{try{renderFeed(JSON.parse(e.data));}catch(_){}});
}
async function boot(){
  const r=await fetch('/api/attention');
  if(r.ok){showAuthed(true);try{renderFeed(await r.json());}catch(_){}start();}
  else{showAuthed(false);}
}
document.getElementById('pair-btn').addEventListener('click',pair);
document.getElementById('code').addEventListener('keydown',e=>{if(e.key==='Enter')pair();});
document.getElementById('logout-btn').addEventListener('click',logout);
boot();"#;
