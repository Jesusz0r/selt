//! JSON-RPC 2.0 over stdio LSP client manager.
//!
//! Spawns language servers lazily on background reader threads, sanitizes `PI_*`
//! environment variables, queues outbound messages until `initialize`/`initialized`
//! completes, and delivers diagnostics, hover, definition, and completion events
//! via non-blocking polling.

mod protocol;

pub use protocol::{
    LspCompletionItem, LspDiagnostic, LspDiagnosticSeverity, LspEvent, LspLocation,
    LspServerConfig, default_server_for_language, encode_rpc_message, path_to_file_uri,
    read_rpc_message, uri_to_rel_path,
};

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::io::{self, BufReader, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::mpsc::{self, Receiver, SyncSender, TrySendError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::terminal::sanitize_child_env;
use protocol::{
    PendingMethod, RpcReadError, parse_completions, parse_diagnostics, parse_hover,
    parse_locations, read_rpc_message_checked,
};

const LSP_STDIN_QUEUE_CAP: usize = 256;
const LSP_RETRY_QUEUE_CAP: usize = 1024;

pub type WakeCallback = Arc<dyn Fn() + Send + Sync>;

pub struct LspClient {
    child: Option<Child>,
    stdin_tx: Option<SyncSender<Vec<u8>>>,
    _writer: Option<JoinHandle<()>>,
    rx: Receiver<Value>,
    _reader: Option<JoinHandle<()>>,
    root_path: PathBuf,
    next_id: u64,
    pending: HashMap<u64, PendingMethod>,
    pending_outbound: Vec<Value>,
    retry_outbound: VecDeque<Vec<u8>>,
    initialized: bool,
    shut_down: bool,
}

impl LspClient {
    pub fn start(
        config: &LspServerConfig,
        root_path: PathBuf,
        wake: Option<WakeCallback>,
    ) -> io::Result<Self> {
        let mut cmd = Command::new(&config.program);
        cmd.args(&config.args)
            .current_dir(&root_path)
            .env_clear()
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        for (k, v) in sanitize_child_env(&[]) {
            cmd.env(k, v);
        }
        let mut child = cmd.spawn()?;

        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| io::Error::other("missing LSP stdin"))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| io::Error::other("missing LSP stdout"))?;

        let (stdin_tx, stdin_rx) = mpsc::sync_channel::<Vec<u8>>(LSP_STDIN_QUEUE_CAP);
        let writer = std::thread::Builder::new()
            .name("selt-lsp-stdin".into())
            .spawn(move || {
                let mut writer = BufWriter::new(stdin);
                while let Ok(bytes) = stdin_rx.recv() {
                    if writer.write_all(&bytes).is_err() || writer.flush().is_err() {
                        break;
                    }
                }
            })?;

        let (tx, rx) = mpsc::channel();
        let reader = std::thread::Builder::new()
            .name("selt-lsp-stdout".into())
            .spawn(move || {
                let mut buf = BufReader::new(stdout);
                loop {
                    match read_rpc_message_checked(&mut buf) {
                        Ok(Some(msg)) => {
                            if tx.send(msg).is_err() {
                                break;
                            }
                            if let Some(cb) = &wake {
                                cb();
                            }
                        }
                        Ok(None) => break,
                        Err(RpcReadError::MalformedJson(_)) => {
                            // Full `Content-Length` body was already consumed; stream framing
                            // remains synchronized so skip only this malformed JSON frame.
                            continue;
                        }
                        Err(RpcReadError::Fatal(_)) => break,
                    }
                }
                let _ = tx.send(json!({ "__selt_exited": true }));
                if let Some(cb) = &wake {
                    cb();
                }
            })?;

        let mut client = Self {
            child: Some(child),
            stdin_tx: Some(stdin_tx),
            _writer: Some(writer),
            rx,
            _reader: Some(reader),
            root_path,
            next_id: 1,
            pending: HashMap::new(),
            pending_outbound: Vec::new(),
            retry_outbound: VecDeque::new(),
            initialized: false,
            shut_down: false,
        };
        client.send_initialize()?;
        Ok(client)
    }

    fn flush_retry_outbound(&mut self) -> io::Result<()> {
        let Some(stdin_tx) = self.stdin_tx.as_ref() else {
            self.retry_outbound.clear();
            return Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "LSP stdin is closed",
            ));
        };
        while let Some(bytes) = self.retry_outbound.pop_front() {
            match stdin_tx.try_send(bytes) {
                Ok(()) => {}
                Err(TrySendError::Full(bytes)) => {
                    self.retry_outbound.push_front(bytes);
                    return Ok(());
                }
                Err(TrySendError::Disconnected(_)) => {
                    self.retry_outbound.clear();
                    return Err(io::Error::new(
                        io::ErrorKind::BrokenPipe,
                        "LSP writer disconnected",
                    ));
                }
            }
        }
        Ok(())
    }

    fn send_or_queue(&mut self, msg: &Value) {
        if self.flush_retry_outbound().is_err() {
            return;
        }
        let bytes = encode_rpc_message(msg);
        if !self.retry_outbound.is_empty() {
            if self.retry_outbound.len() < LSP_RETRY_QUEUE_CAP {
                self.retry_outbound.push_back(bytes);
            }
            return;
        }
        let Some(stdin_tx) = self.stdin_tx.as_ref() else {
            return;
        };
        if let Err(TrySendError::Full(bytes)) = stdin_tx.try_send(bytes)
            && self.retry_outbound.len() < LSP_RETRY_QUEUE_CAP
        {
            self.retry_outbound.push_back(bytes);
        }
    }

    fn send_raw(&mut self, msg: &Value) -> io::Result<()> {
        self.flush_retry_outbound()?;
        if !self.retry_outbound.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                "LSP outbound queue full",
            ));
        }
        let Some(stdin_tx) = self.stdin_tx.as_ref() else {
            return Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "LSP stdin is closed",
            ));
        };
        let bytes = encode_rpc_message(msg);
        match stdin_tx.try_send(bytes) {
            Ok(()) => Ok(()),
            Err(TrySendError::Full(_)) => Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                "LSP outbound queue full",
            )),
            Err(TrySendError::Disconnected(_)) => Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "LSP writer disconnected",
            )),
        }
    }

    fn send_after_init(&mut self, msg: Value) -> io::Result<()> {
        if self.initialized {
            self.send_raw(&msg)
        } else {
            self.pending_outbound.push(msg);
            Ok(())
        }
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
        let msg = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params
        });
        if matches!(kind, PendingMethod::Initialize) {
            self.send_raw(&msg)?;
        } else {
            self.send_after_init(msg)?;
        }
        Ok(id)
    }

    fn send_notification(&mut self, method: &str, params: Value) -> io::Result<()> {
        self.send_after_init(json!({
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
        let _ = self.flush_retry_outbound();
        let mut events = Vec::new();
        while let Ok(msg) = self.rx.try_recv() {
            if msg.get("__selt_exited").and_then(Value::as_bool) == Some(true) {
                events.push(LspEvent::Exited);
                continue;
            }
            if let Some(method) = msg.get("method").and_then(Value::as_str) {
                if let Some(req_id) = msg.get("id") {
                    // Server-to-client request: respond cleanly so servers like
                    // rust-analyzer / gopls / pyright never stall waiting for an answer.
                    let reply = match method {
                        "workspace/configuration" => {
                            let count = msg
                                .get("params")
                                .and_then(|p| p.get("items"))
                                .and_then(Value::as_array)
                                .map_or(0, Vec::len);
                            json!({
                                "jsonrpc": "2.0",
                                "id": req_id,
                                "result": vec![Value::Null; count]
                            })
                        }
                        "client/registerCapability"
                        | "client/unregisterCapability"
                        | "window/workDoneProgress/create"
                        | "window/showMessageRequest"
                        | "workspace/semanticTokens/refresh"
                        | "workspace/inlayHint/refresh"
                        | "workspace/codeLens/refresh"
                        | "workspace/diagnostic/refresh" => {
                            json!({
                                "jsonrpc": "2.0",
                                "id": req_id,
                                "result": null
                            })
                        }
                        "workspace/applyEdit" => {
                            json!({
                                "jsonrpc": "2.0",
                                "id": req_id,
                                "result": { "applied": false }
                            })
                        }
                        _ => {
                            json!({
                                "jsonrpc": "2.0",
                                "id": req_id,
                                "error": {
                                    "code": -32601,
                                    "message": format!("Method not supported: {method}")
                                }
                            })
                        }
                    };
                    self.send_or_queue(&reply);
                    continue;
                }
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
                        self.send_or_queue(&json!({
                            "jsonrpc": "2.0",
                            "method": "initialized",
                            "params": {}
                        }));
                        let queued = std::mem::take(&mut self.pending_outbound);
                        for outbound in queued {
                            self.send_or_queue(&outbound);
                        }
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
        if self.shut_down {
            return;
        }
        self.shut_down = true;
        let _ = self.send_raw(&json!({
            "jsonrpc": "2.0",
            "id": self.next_id,
            "method": "shutdown",
            "params": null
        }));
        self.next_id += 1;
        let _ = self.send_raw(&json!({
            "jsonrpc": "2.0",
            "method": "exit",
            "params": null
        }));
        self.stdin_tx.take();

        let Some(mut child) = self.child.take() else {
            return;
        };
        let writer = self._writer.take();
        let reader = self._reader.take();
        if matches!(child.try_wait(), Ok(Some(_)) | Err(_)) {
            return;
        }
        let child_pid = child.id();
        let spawn_res = std::thread::Builder::new()
            .name("selt-lsp-reaper".into())
            .spawn(move || {
                let deadline = Instant::now() + Duration::from_millis(120);
                while Instant::now() < deadline {
                    if matches!(child.try_wait(), Ok(Some(_)) | Err(_)) {
                        drop(writer);
                        drop(reader);
                        return;
                    }
                    std::thread::sleep(Duration::from_millis(10));
                }
                let _ = child.kill();
                let _ = child.wait();
                drop(writer);
                drop(reader);
            });
        if spawn_res.is_err() {
            #[cfg(unix)]
            if let Ok(pid) = libc::pid_t::try_from(child_pid)
                && pid > 0
            {
                // SAFETY: `child_pid` is the live child PID spawned by this client.
                unsafe {
                    libc::kill(pid, libc::SIGKILL);
                }
            }
            #[cfg(not(unix))]
            let _ = child_pid;
        }
    }
}

impl Drop for LspClient {
    fn drop(&mut self) {
        self.shutdown();
    }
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
    fn file_uri_round_trips_non_ascii_and_reserved_chars() {
        let root = std::env::temp_dir().join(format!("selt-uri-{}", Uuid::new_v4()));
        let sub = root.join("español dir");
        std::fs::create_dir_all(&sub).unwrap();
        let file = sub.join("código #1%? .rs");
        std::fs::write(&file, "").unwrap();

        let uri = path_to_file_uri(&file);
        assert!(!uri.contains('ñ'));
        assert!(!uri.contains(' '));
        assert!(uri.contains("%23"));
        assert!(uri.contains("%25"));
        assert!(uri.contains("%3F"));

        let rel = uri_to_rel_path(&uri, &root).unwrap();
        assert_eq!(rel, "español dir/código #1%? .rs");

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn mock_stdio_lsp_lifecycle_delivers_diagnostics_and_hover() {
        let root = std::env::temp_dir().join(format!("selt-lsp-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        let canonical = std::fs::canonicalize(&root).unwrap();
        let file_path = canonical.join("main.rs");
        std::fs::write(&file_path, "fn main() {}\n").unwrap();
        let file_uri = path_to_file_uri(&file_path);

        // Strictly asserts that `initialized` arrives before `didOpen`/`hover`.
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

initialized = False
while True:
    msg = read_msg()
    if msg is None:
        break
    method = msg.get('method')
    if method == 'initialize':
        send_msg({"jsonrpc": "2.0", "id": msg['id'], "result": {"capabilities": {}}})
    elif method == 'initialized':
        initialized = True
    elif method == 'textDocument/didOpen':
        assert initialized, "didOpen arrived before initialized!"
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
        assert initialized, "hover arrived before initialized!"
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
        // Queue both before `initialize` completes; client must flush after `initialized`.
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

    #[test]
    fn lsp_client_answers_server_requests_and_survives_malformed_frame() {
        let root = std::env::temp_dir().join(format!("selt-lsp-req-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        let canonical = std::fs::canonicalize(&root).unwrap();
        let file_path = canonical.join("lib.rs");
        std::fs::write(&file_path, "pub fn hi() {}\n").unwrap();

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

def send_raw(data):
    sys.stdout.buffer.write(f"Content-Length: {len(data)}\r\n\r\n".encode('utf-8') + data)
    sys.stdout.buffer.flush()

seen_replies = {}
pending_hover_id = None

def maybe_reply_hover():
    global pending_hover_id
    if pending_hover_id is not None and len(seen_replies) == 3:
        send_msg({"jsonrpc": "2.0", "id": pending_hover_id, "result": {"contents": "ok-after-server-reqs"}})
        pending_hover_id = None

while True:
    msg = read_msg()
    if msg is None:
        break
    method = msg.get('method')
    if method is None and 'id' in msg:
        rid = msg['id']
        if rid == 101:
            assert 'result' in msg, f"bad progress reply: {msg}"
            seen_replies[101] = True
        elif rid == 102:
            assert msg['result'] == [None, None], f"bad config reply: {msg}"
            seen_replies[102] = True
        elif rid == 103:
            assert 'result' in msg, f"bad register reply: {msg}"
            seen_replies[103] = True
        maybe_reply_hover()
    elif method == 'initialize':
        send_msg({"jsonrpc": "2.0", "id": msg['id'], "result": {"capabilities": {}}})
    elif method == 'initialized':
        # Inject one malformed JSON frame first; client reader must survive it.
        send_raw(b"{not valid json")
        # Send server-to-client requests and require valid replies before answering hover.
        send_msg({"jsonrpc": "2.0", "id": 101, "method": "window/workDoneProgress/create", "params": {"token": "t1"}})
        send_msg({"jsonrpc": "2.0", "id": 102, "method": "workspace/configuration", "params": {"items": [{"section": "rust"}, {"section": "cargo"}]}})
        send_msg({"jsonrpc": "2.0", "id": 103, "method": "client/registerCapability", "params": {"registrations": []}})
    elif method == 'textDocument/hover':
        pending_hover_id = msg['id']
        maybe_reply_hover()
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
        let hover_id = client.request_hover(&file_path, 0, 0).unwrap();

        let deadline = Instant::now() + Duration::from_secs(3);
        let mut got_hover = false;
        while Instant::now() < deadline && !got_hover {
            for ev in client.poll_events() {
                if let LspEvent::Hover { request_id, text } = ev
                    && request_id == hover_id
                {
                    assert_eq!(text.as_deref(), Some("ok-after-server-reqs"));
                    got_hover = true;
                }
            }
            if !got_hover {
                std::thread::sleep(Duration::from_millis(15));
            }
        }
        assert!(
            got_hover,
            "expected hover after server-to-client requests and malformed frame"
        );
        client.shutdown();
        let _ = std::fs::remove_dir_all(&canonical);
    }

    #[test]
    fn rpc_reader_distinguishes_malformed_json_from_fatal_oversized_or_missing_header() {
        // Malformed JSON after valid Content-Length consumes the exact frame, leaving the next frame intact.
        let bad_body = b"{broken";
        let good_msg = json!({"jsonrpc": "2.0", "id": 7, "result": null});
        let mut stream = format!("Content-Length: {}\r\n\r\n", bad_body.len()).into_bytes();
        stream.extend_from_slice(bad_body);
        stream.extend_from_slice(&encode_rpc_message(&good_msg));

        let mut cursor = Cursor::new(stream);
        assert!(matches!(
            read_rpc_message_checked(&mut cursor),
            Err(RpcReadError::MalformedJson(_))
        ));
        assert_eq!(
            read_rpc_message_checked(&mut cursor).unwrap(),
            Some(good_msg)
        );

        // Oversized frame (> 64 MiB) is fatal immediately without consuming its body.
        let oversized = format!(
            "Content-Length: {}\r\n\r\nUNCONSUMED_BODY",
            protocol::MAX_LSP_MESSAGE_BYTES + 1
        );
        let mut over_cursor = Cursor::new(oversized.into_bytes());
        assert!(matches!(
            read_rpc_message_checked(&mut over_cursor),
            Err(RpcReadError::Fatal(_))
        ));

        // Missing Content-Length header is fatal.
        let mut missing_cursor = Cursor::new(b"X-Other: 1\r\n\r\n{}".to_vec());
        assert!(matches!(
            read_rpc_message_checked(&mut missing_cursor),
            Err(RpcReadError::Fatal(_))
        ));
    }

    #[test]
    fn lsp_client_exits_cleanly_on_oversized_frame_instead_of_desyncing() {
        let root = std::env::temp_dir().join(format!("selt-lsp-big-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        let canonical = std::fs::canonicalize(&root).unwrap();

        let py_script = r#"
import sys
# Send an oversized Content-Length header (> 64 MiB) followed by garbage without newlines.
sys.stdout.buffer.write(b"Content-Length: 100000000\r\n\r\n" + b"X" * 4096)
sys.stdout.buffer.flush()
sys.stdin.buffer.read()
"#;
        let cfg = LspServerConfig {
            language_id: "rust",
            program: "python3".into(),
            args: vec!["-u".into(), "-c".into(), py_script.into()],
        };
        let mut client = LspClient::start(&cfg, canonical.clone(), None).unwrap();

        let deadline = Instant::now() + Duration::from_secs(3);
        let mut exited = false;
        while Instant::now() < deadline && !exited {
            if client
                .poll_events()
                .iter()
                .any(|ev| matches!(ev, LspEvent::Exited))
            {
                exited = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(15));
        }
        assert!(exited, "expected LspEvent::Exited on oversized frame");
        client.shutdown();
        let _ = std::fs::remove_dir_all(&canonical);
    }

    #[test]
    fn lsp_client_queues_and_flushes_control_messages_and_replies_on_full_stdin() {
        let (stdin_tx, stdin_rx) = mpsc::sync_channel::<Vec<u8>>(1);
        let (msg_tx, msg_rx) = mpsc::channel::<Value>();
        // Fill the 1-slot outbound channel so every immediate try_send hits Full.
        stdin_tx.try_send(b"sentinel".to_vec()).unwrap();

        let mut pending = HashMap::new();
        pending.insert(1, PendingMethod::Initialize);
        let queued_open = json!({
            "jsonrpc": "2.0",
            "method": "textDocument/didOpen",
            "params": { "textDocument": { "uri": "file:///a.rs" } }
        });

        let mut client = LspClient {
            child: None,
            stdin_tx: Some(stdin_tx),
            _writer: None,
            rx: msg_rx,
            _reader: None,
            root_path: PathBuf::from("/tmp"),
            next_id: 2,
            pending,
            pending_outbound: vec![queued_open],
            retry_outbound: VecDeque::new(),
            initialized: false,
            shut_down: true,
        };

        // Feed initialize response + a server-to-client request while stdin_tx is full.
        msg_tx
            .send(json!({ "jsonrpc": "2.0", "id": 1, "result": { "capabilities": {} } }))
            .unwrap();
        msg_tx
            .send(json!({
                "jsonrpc": "2.0",
                "id": 99,
                "method": "workspace/configuration",
                "params": { "items": [{ "section": "rust" }] }
            }))
            .unwrap();

        let _ = client.poll_events();
        assert!(client.initialized);
        // initialized + queued didOpen + server-request reply must all be buffered, not dropped.
        assert_eq!(client.retry_outbound.len(), 3);

        // Free space in stdin_tx one slot at a time and verify FIFO delivery on poll_events().
        assert_eq!(stdin_rx.try_recv().unwrap(), b"sentinel");
        let _ = client.poll_events();
        assert_eq!(client.retry_outbound.len(), 2);
        let first = read_rpc_message(&mut Cursor::new(stdin_rx.try_recv().unwrap()))
            .unwrap()
            .unwrap();
        assert_eq!(first["method"], "initialized");

        let _ = client.poll_events();
        assert_eq!(client.retry_outbound.len(), 1);
        let second = read_rpc_message(&mut Cursor::new(stdin_rx.try_recv().unwrap()))
            .unwrap()
            .unwrap();
        assert_eq!(second["method"], "textDocument/didOpen");

        let _ = client.poll_events();
        assert!(client.retry_outbound.is_empty());
        let third = read_rpc_message(&mut Cursor::new(stdin_rx.try_recv().unwrap()))
            .unwrap()
            .unwrap();
        assert_eq!(third["id"], 99);
        assert_eq!(third["result"], json!([null]));
    }
}
