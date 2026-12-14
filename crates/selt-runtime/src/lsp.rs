//! JSON-RPC 2.0 over stdio LSP client manager.
//!
//! Spawns language servers lazily on background reader threads and delivers
//! diagnostics, hover, definition, and completion events via non-blocking polling.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::{self, BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::Arc;
use std::sync::mpsc::{self, Receiver};
use std::thread::JoinHandle;

use serde_json::{Value, json};

pub type WakeCallback = Arc<dyn Fn() + Send + Sync>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LspDiagnosticSeverity {
    Error,
    Warning,
    Info,
    Hint,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LspDiagnostic {
    pub rel_path: String,
    pub line: u32,
    pub col: u32,
    pub end_line: u32,
    pub end_col: u32,
    pub severity: LspDiagnosticSeverity,
    pub message: String,
    pub source: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LspLocation {
    pub rel_path: String,
    pub line: u32,
    pub col: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LspCompletionItem {
    pub label: String,
    pub detail: Option<String>,
}

#[derive(Debug, Clone)]
pub struct LspServerConfig {
    pub language_id: &'static str,
    pub program: String,
    pub args: Vec<String>,
}

pub fn default_server_for_language(lang: &str) -> Option<LspServerConfig> {
    match lang {
        "rust" => Some(LspServerConfig {
            language_id: "rust",
            program: "rust-analyzer".into(),
            args: Vec::new(),
        }),
        "typescript" | "tsx" | "javascript" | "jsx" => Some(LspServerConfig {
            language_id: "typescript",
            program: "typescript-language-server".into(),
            args: vec!["--stdio".into()],
        }),
        "python" => Some(LspServerConfig {
            language_id: "python",
            program: "pyright-langserver".into(),
            args: vec!["--stdio".into()],
        }),
        "go" => Some(LspServerConfig {
            language_id: "go",
            program: "gopls".into(),
            args: Vec::new(),
        }),
        "c" | "cpp" => Some(LspServerConfig {
            language_id: "cpp",
            program: "clangd".into(),
            args: Vec::new(),
        }),
        _ => None,
    }
}

pub fn path_to_file_uri(path: &Path) -> String {
    let raw = path.to_string_lossy();
    let encoded: String = raw
        .bytes()
        .map(|b| match b {
            b' ' => "%20".to_string(),
            b'#' => "%23".to_string(),
            b'%' => "%25".to_string(),
            b'?' => "%3F".to_string(),
            other => (other as char).to_string(),
        })
        .collect();
    if encoded.starts_with('/') {
        format!("file://{encoded}")
    } else {
        format!("file:///{encoded}")
    }
}

pub fn uri_to_rel_path(uri: &str, root: &Path) -> Option<String> {
    let raw = uri.strip_prefix("file://")?;
    let decoded = raw
        .replace("%20", " ")
        .replace("%23", "#")
        .replace("%3F", "?")
        .replace("%25", "%");
    let path = PathBuf::from(&decoded);
    let canon_root = std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    let canon_path = std::fs::canonicalize(&path).unwrap_or(path);
    let rel = canon_path.strip_prefix(&canon_root).ok()?;
    Some(rel.to_string_lossy().replace('\\', "/"))
}

pub fn encode_rpc_message(payload: &Value) -> Vec<u8> {
    let body = serde_json::to_vec(payload).unwrap_or_default();
    let header = format!("Content-Length: {}\r\n\r\n", body.len());
    let mut out = Vec::with_capacity(header.len() + body.len());
    out.extend_from_slice(header.as_bytes());
    out.extend_from_slice(&body);
    out
}

pub fn read_rpc_message(reader: &mut impl BufRead) -> io::Result<Option<Value>> {
    let mut content_length: Option<usize> = None;
    loop {
        let mut line = String::new();
        let bytes = reader.read_line(&mut line)?;
        if bytes == 0 {
            return Ok(None);
        }
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if trimmed.is_empty() {
            break;
        }
        if let Some((name, val)) = trimmed.split_once(':')
            && name.eq_ignore_ascii_case("Content-Length")
            && let Ok(len) = val.trim().parse::<usize>()
        {
            content_length = Some(len);
        }
    }
    let Some(len) = content_length else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "missing Content-Length header",
        ));
    };
    if len > 64 * 1024 * 1024 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "LSP message exceeds 64 MiB limit",
        ));
    }
    let mut body = vec![0u8; len];
    reader.read_exact(&mut body)?;
    let val =
        serde_json::from_slice(&body).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    Ok(Some(val))
}

#[derive(Debug, Clone)]
pub enum LspEvent {
    Diagnostics {
        rel_path: String,
        items: Vec<LspDiagnostic>,
    },
    Hover {
        request_id: u64,
        text: Option<String>,
    },
    Definition {
        request_id: u64,
        locations: Vec<LspLocation>,
    },
    Completions {
        request_id: u64,
        items: Vec<LspCompletionItem>,
    },
    Exited,
}

#[derive(Debug, Clone, Copy)]
enum PendingMethod {
    Initialize,
    Hover,
    Definition,
    Completion,
}

pub struct LspClient {
    child: Child,
    stdin: ChildStdin,
    rx: Receiver<Value>,
    _reader: JoinHandle<()>,
    root_path: PathBuf,
    next_id: u64,
    pending: HashMap<u64, PendingMethod>,
    initialized: bool,
}

impl LspClient {
    pub fn start(
        config: &LspServerConfig,
        root_path: PathBuf,
        wake: Option<WakeCallback>,
    ) -> io::Result<Self> {
        let mut child = Command::new(&config.program)
            .args(&config.args)
            .current_dir(&root_path)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()?;

        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| io::Error::other("missing LSP stdin"))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| io::Error::other("missing LSP stdout"))?;

        let (tx, rx) = mpsc::channel();
        let reader = std::thread::spawn(move || {
            let mut buf = BufReader::new(stdout);
            while let Ok(Some(msg)) = read_rpc_message(&mut buf) {
                if tx.send(msg).is_err() {
                    break;
                }
                if let Some(cb) = &wake {
                    cb();
                }
            }
            let _ = tx.send(json!({ "__selt_exited": true }));
            if let Some(cb) = &wake {
                cb();
            }
        });

        let mut client = Self {
            child,
            stdin,
            rx,
            _reader: reader,
            root_path,
            next_id: 1,
            pending: HashMap::new(),
            initialized: false,
        };
        client.send_initialize()?;
        Ok(client)
    }

    fn send_raw(&mut self, msg: &Value) -> io::Result<()> {
        let bytes = encode_rpc_message(msg);
        self.stdin.write_all(&bytes)?;
        self.stdin.flush()
    }

    fn send_request(
        &mut self,
        method: &str,
        params: Value,
        kind: PendingMethod,
    ) -> io::Result<u64> {
        let id = self.next_id;
        self.next_id += 1;
        self.pending.insert(id, kind);
        self.send_raw(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params
        }))?;
        Ok(id)
    }

    fn send_notification(&mut self, method: &str, params: Value) -> io::Result<()> {
        self.send_raw(&json!({
            "jsonrpc": "2.0",
            "method": method,
            "params": params
        }))
    }

    fn send_initialize(&mut self) -> io::Result<()> {
        let root_uri = path_to_file_uri(&self.root_path);
        self.send_request(
            "initialize",
            json!({
                "processId": std::process::id(),
                "rootUri": root_uri,
                "capabilities": {
                    "textDocument": {
                        "publishDiagnostics": {},
                        "hover": { "contentFormat": ["plaintext", "markdown"] },
                        "completion": { "completionItem": { "snippetSupport": false } },
                        "definition": {}
                    }
                }
            }),
            PendingMethod::Initialize,
        )?;
        Ok(())
    }

    pub fn did_open(
        &mut self,
        abs_path: &Path,
        language_id: &str,
        version: i32,
        text: &str,
    ) -> io::Result<()> {
        self.send_notification(
            "textDocument/didOpen",
            json!({
                "textDocument": {
                    "uri": path_to_file_uri(abs_path),
                    "languageId": language_id,
                    "version": version,
                    "text": text
                }
            }),
        )
    }

    pub fn did_change(&mut self, abs_path: &Path, version: i32, text: &str) -> io::Result<()> {
        self.send_notification(
            "textDocument/didChange",
            json!({
                "textDocument": {
                    "uri": path_to_file_uri(abs_path),
                    "version": version
                },
                "contentChanges": [{ "text": text }]
            }),
        )
    }

    pub fn did_save(&mut self, abs_path: &Path) -> io::Result<()> {
        self.send_notification(
            "textDocument/didSave",
            json!({
                "textDocument": { "uri": path_to_file_uri(abs_path) }
            }),
        )
    }

    pub fn did_close(&mut self, abs_path: &Path) -> io::Result<()> {
        self.send_notification(
            "textDocument/didClose",
            json!({
                "textDocument": { "uri": path_to_file_uri(abs_path) }
            }),
        )
    }

    pub fn request_hover(&mut self, abs_path: &Path, line: u32, col: u32) -> io::Result<u64> {
        self.send_request(
            "textDocument/hover",
            json!({
                "textDocument": { "uri": path_to_file_uri(abs_path) },
                "position": { "line": line, "character": col }
            }),
            PendingMethod::Hover,
        )
    }

    pub fn request_definition(&mut self, abs_path: &Path, line: u32, col: u32) -> io::Result<u64> {
        self.send_request(
            "textDocument/definition",
            json!({
                "textDocument": { "uri": path_to_file_uri(abs_path) },
                "position": { "line": line, "character": col }
            }),
            PendingMethod::Definition,
        )
    }

    pub fn request_completion(&mut self, abs_path: &Path, line: u32, col: u32) -> io::Result<u64> {
        self.send_request(
            "textDocument/completion",
            json!({
                "textDocument": { "uri": path_to_file_uri(abs_path) },
                "position": { "line": line, "character": col }
            }),
            PendingMethod::Completion,
        )
    }

    pub fn poll_events(&mut self) -> Vec<LspEvent> {
        let mut events = Vec::new();
        while let Ok(msg) = self.rx.try_recv() {
            if msg.get("__selt_exited").and_then(Value::as_bool) == Some(true) {
                events.push(LspEvent::Exited);
                continue;
            }
            if let Some(method) = msg.get("method").and_then(Value::as_str) {
                if method == "textDocument/publishDiagnostics"
                    && let Some(params) = msg.get("params")
                    && let Some(uri) = params.get("uri").and_then(Value::as_str)
                    && let Some(rel_path) = uri_to_rel_path(uri, &self.root_path)
                {
                    let items = parse_diagnostics(&rel_path, params.get("diagnostics"));
                    events.push(LspEvent::Diagnostics { rel_path, items });
                }
                continue;
            }
            if let Some(id) = msg.get("id").and_then(Value::as_u64)
                && let Some(kind) = self.pending.remove(&id)
            {
                let result = msg.get("result").unwrap_or(&Value::Null);
                match kind {
                    PendingMethod::Initialize => {
                        self.initialized = true;
                        let _ = self.send_notification("initialized", json!({}));
                    }
                    PendingMethod::Hover => {
                        events.push(LspEvent::Hover {
                            request_id: id,
                            text: parse_hover(result),
                        });
                    }
                    PendingMethod::Definition => {
                        events.push(LspEvent::Definition {
                            request_id: id,
                            locations: parse_locations(result, &self.root_path),
                        });
                    }
                    PendingMethod::Completion => {
                        events.push(LspEvent::Completions {
                            request_id: id,
                            items: parse_completions(result),
                        });
                    }
                }
            }
        }
        events
    }

    pub fn shutdown(&mut self) {
        let _ = self.send_raw(&json!({
            "jsonrpc": "2.0",
            "id": self.next_id,
            "method": "shutdown",
            "params": null
        }));
        self.next_id += 1;
        let _ = self.send_notification("exit", json!(null));
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Drop for LspClient {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn parse_diagnostics(rel_path: &str, raw: Option<&Value>) -> Vec<LspDiagnostic> {
    let Some(Value::Array(arr)) = raw else {
        return Vec::new();
    };
    arr.iter()
        .filter_map(|item| {
            let message = item.get("message")?.as_str()?.to_string();
            let range = item.get("range")?;
            let start = range.get("start")?;
            let end = range.get("end")?;
            let line = start.get("line")?.as_u64()? as u32;
            let col = start.get("character")?.as_u64()? as u32;
            let end_line = end.get("line")?.as_u64()? as u32;
            let end_col = end.get("character")?.as_u64()? as u32;
            let severity = match item.get("severity").and_then(Value::as_u64).unwrap_or(1) {
                1 => LspDiagnosticSeverity::Error,
                2 => LspDiagnosticSeverity::Warning,
                3 => LspDiagnosticSeverity::Info,
                _ => LspDiagnosticSeverity::Hint,
            };
            let source = item.get("source").and_then(Value::as_str).map(String::from);
            Some(LspDiagnostic {
                rel_path: rel_path.to_string(),
                line,
                col,
                end_line,
                end_col,
                severity,
                message,
                source,
            })
        })
        .collect()
}

fn parse_hover(result: &Value) -> Option<String> {
    let contents = result.get("contents")?;
    match contents {
        Value::String(s) => Some(s.clone()),
        Value::Object(obj) => obj.get("value").and_then(Value::as_str).map(String::from),
        Value::Array(arr) => {
            let parts: Vec<String> = arr
                .iter()
                .filter_map(|v| match v {
                    Value::String(s) => Some(s.clone()),
                    Value::Object(obj) => {
                        obj.get("value").and_then(Value::as_str).map(String::from)
                    }
                    _ => None,
                })
                .collect();
            if parts.is_empty() {
                None
            } else {
                Some(parts.join("\n"))
            }
        }
        _ => None,
    }
}

fn parse_locations(result: &Value, root: &Path) -> Vec<LspLocation> {
    let items = match result {
        Value::Array(arr) => arr.as_slice(),
        Value::Object(_) => std::slice::from_ref(result),
        _ => return Vec::new(),
    };
    items
        .iter()
        .filter_map(|loc| {
            let uri = loc
                .get("uri")
                .or_else(|| loc.get("targetUri"))
                .and_then(Value::as_str)?;
            let range = loc
                .get("range")
                .or_else(|| loc.get("targetSelectionRange"))?;
            let start = range.get("start")?;
            let rel_path = uri_to_rel_path(uri, root)?;
            Some(LspLocation {
                rel_path,
                line: start.get("line")?.as_u64()? as u32,
                col: start.get("character")?.as_u64()? as u32,
            })
        })
        .collect()
}

fn parse_completions(result: &Value) -> Vec<LspCompletionItem> {
    let items = match result {
        Value::Array(arr) => arr.as_slice(),
        Value::Object(obj) => match obj.get("items").and_then(Value::as_array) {
            Some(arr) => arr.as_slice(),
            None => return Vec::new(),
        },
        _ => return Vec::new(),
    };
    items
        .iter()
        .filter_map(|item| {
            let label = item.get("label")?.as_str()?.to_string();
            let detail = item.get("detail").and_then(Value::as_str).map(String::from);
            Some(LspCompletionItem { label, detail })
        })
        .collect()
}

/// Manages lazy per-(project, language) LSP clients and stores latest diagnostics.
#[derive(Default)]
pub struct LspManager {
    clients: HashMap<(PathBuf, String), LspClient>,
    unavailable: HashSet<(PathBuf, String)>,
    diagnostics: BTreeMap<(PathBuf, String), Vec<LspDiagnostic>>,
    wake: Option<WakeCallback>,
}

impl LspManager {
    pub fn new(wake: Option<WakeCallback>) -> Self {
        Self {
            clients: HashMap::new(),
            unavailable: HashSet::new(),
            diagnostics: BTreeMap::new(),
            wake,
        }
    }

    fn canonical_language(lang: &str) -> &str {
        match lang {
            "typescript" | "tsx" | "javascript" | "jsx" => "typescript",
            "c" | "cpp" => "cpp",
            other => other,
        }
    }

    fn ensure_client(&mut self, root: &Path, lang: &str) -> Option<&mut LspClient> {
        let key_lang = Self::canonical_language(lang).to_string();
        let key = (root.to_path_buf(), key_lang.clone());
        if self.unavailable.contains(&key) {
            return None;
        }
        if !self.clients.contains_key(&key) {
            let Some(cfg) = default_server_for_language(lang) else {
                self.unavailable.insert(key);
                return None;
            };
            match LspClient::start(&cfg, root.to_path_buf(), self.wake.clone()) {
                Ok(client) => {
                    self.clients.insert(key.clone(), client);
                }
                Err(_) => {
                    self.unavailable.insert(key);
                    return None;
                }
            }
        }
        self.clients.get_mut(&key)
    }

    pub fn did_open(
        &mut self,
        root: &Path,
        rel_path: &str,
        language: &str,
        version: i32,
        text: &str,
    ) {
        let abs = root.join(rel_path);
        if let Some(client) = self.ensure_client(root, language) {
            let _ = client.did_open(&abs, language, version, text);
        }
    }

    pub fn did_change(
        &mut self,
        root: &Path,
        rel_path: &str,
        language: &str,
        version: i32,
        text: &str,
    ) {
        let key = (
            root.to_path_buf(),
            Self::canonical_language(language).to_string(),
        );
        if let Some(client) = self.clients.get_mut(&key) {
            let _ = client.did_change(&root.join(rel_path), version, text);
        }
    }

    pub fn did_save(&mut self, root: &Path, rel_path: &str, language: &str) {
        let key = (
            root.to_path_buf(),
            Self::canonical_language(language).to_string(),
        );
        if let Some(client) = self.clients.get_mut(&key) {
            let _ = client.did_save(&root.join(rel_path));
        }
    }

    pub fn did_close(&mut self, root: &Path, rel_path: &str, language: &str) {
        let key = (
            root.to_path_buf(),
            Self::canonical_language(language).to_string(),
        );
        if let Some(client) = self.clients.get_mut(&key) {
            let _ = client.did_close(&root.join(rel_path));
        }
    }

    /// Polls all active LSP clients and returns `(project_root, rel_path)` keys
    /// whose diagnostics changed.
    pub fn poll(&mut self) -> Vec<(PathBuf, String)> {
        let mut updated = Vec::new();
        let mut exited = Vec::new();
        for ((root, lang), client) in &mut self.clients {
            for ev in client.poll_events() {
                match ev {
                    LspEvent::Diagnostics { rel_path, items } => {
                        self.diagnostics
                            .insert((root.clone(), rel_path.clone()), items);
                        updated.push((root.clone(), rel_path));
                    }
                    LspEvent::Exited => {
                        exited.push((root.clone(), lang.clone()));
                    }
                    LspEvent::Hover { .. }
                    | LspEvent::Definition { .. }
                    | LspEvent::Completions { .. } => {}
                }
            }
        }
        for key in exited {
            self.clients.remove(&key);
        }
        updated
    }

    pub fn diagnostics_for(&self, root: &Path, rel_path: &str) -> &[LspDiagnostic] {
        self.diagnostics
            .get(&(root.to_path_buf(), rel_path.to_string()))
            .map(Vec::as_slice)
            .unwrap_or(&[])
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;
    use std::time::{Duration, Instant};
    use uuid::Uuid;

    #[test]
    fn rpc_framing_round_trip() {
        let msg = json!({"jsonrpc": "2.0", "id": 1, "method": "initialize"});
        let encoded = encode_rpc_message(&msg);
        let mut cursor = Cursor::new(encoded);
        let decoded = read_rpc_message(&mut cursor).unwrap().unwrap();
        assert_eq!(decoded, msg);
        assert!(read_rpc_message(&mut cursor).unwrap().is_none());
    }

    #[test]
    fn mock_stdio_lsp_lifecycle_delivers_diagnostics_and_hover() {
        let root = std::env::temp_dir().join(format!("selt-lsp-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        let canonical = std::fs::canonicalize(&root).unwrap();
        let file_path = canonical.join("main.rs");
        std::fs::write(&file_path, "fn main() {}\n").unwrap();
        let file_uri = path_to_file_uri(&file_path);

        let py_script = r#"
import sys, json

def read_msg():
    length = None
    while True:
        line = sys.stdin.buffer.readline()
        if not line:
            return None
        s = line.decode('utf-8').strip()
        if not s:
            break
        if s.lower().startswith('content-length:'):
            length = int(s.split(':', 1)[1].strip())
    if length is None:
        return None
    body = sys.stdin.buffer.read(length)
    return json.loads(body.decode('utf-8'))

def send_msg(obj):
    data = json.dumps(obj).encode('utf-8')
    sys.stdout.buffer.write(f"Content-Length: {len(data)}\r\n\r\n".encode('utf-8') + data)
    sys.stdout.buffer.flush()

while True:
    msg = read_msg()
    if msg is None:
        break
    method = msg.get('method')
    if method == 'initialize':
        send_msg({"jsonrpc": "2.0", "id": msg['id'], "result": {"capabilities": {}}})
    elif method == 'textDocument/didOpen':
        uri = msg['params']['textDocument']['uri']
        send_msg({
            "jsonrpc": "2.0",
            "method": "textDocument/publishDiagnostics",
            "params": {
                "uri": uri,
                "diagnostics": [{
                    "range": {"start": {"line": 0, "character": 3}, "end": {"line": 0, "character": 7}},
                    "severity": 2,
                    "source": "mock-ra",
                    "message": "unused function"
                }]
            }
        })
    elif method == 'textDocument/hover':
        send_msg({"jsonrpc": "2.0", "id": msg['id'], "result": {"contents": {"kind": "plaintext", "value": "fn main()"}}})
    elif method == 'shutdown':
        send_msg({"jsonrpc": "2.0", "id": msg['id'], "result": None})
        break
"#;

        let cfg = LspServerConfig {
            language_id: "rust",
            program: "python3".into(),
            args: vec!["-u".into(), "-c".into(), py_script.into()],
        };
        let mut client = LspClient::start(&cfg, canonical.clone(), None).unwrap();
        client
            .did_open(&file_path, "rust", 1, "fn main() {}\n")
            .unwrap();
        let hover_id = client.request_hover(&file_path, 0, 4).unwrap();

        let deadline = Instant::now() + Duration::from_secs(3);
        let mut got_diag = false;
        let mut got_hover = false;
        while Instant::now() < deadline && !(got_diag && got_hover) {
            for ev in client.poll_events() {
                match ev {
                    LspEvent::Diagnostics { rel_path, items } => {
                        assert_eq!(rel_path, "main.rs");
                        assert_eq!(items.len(), 1);
                        assert_eq!(items[0].message, "unused function");
                        assert_eq!(items[0].severity, LspDiagnosticSeverity::Warning);
                        got_diag = true;
                    }
                    LspEvent::Hover { request_id, text } if request_id == hover_id => {
                        assert_eq!(text.as_deref(), Some("fn main()"));
                        got_hover = true;
                    }
                    _ => {}
                }
            }
            if !(got_diag && got_hover) {
                std::thread::sleep(Duration::from_millis(20));
            }
        }
        assert!(
            got_diag,
            "expected publishDiagnostics from mock LSP ({file_uri})"
        );
        assert!(got_hover, "expected hover response from mock LSP");
        client.shutdown();

        let _ = std::fs::remove_dir_all(&canonical);
    }
}
