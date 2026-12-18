//! Authenticated local Unix-domain CLI control server & client
//! (`v0.1.80:electron/cli-server.ts`, `cli-client.ts`, `shared/cli-protocol.ts`).
//!
//! Serves both the `selt` CLI subcommands (`open`, `verify`, `preview`, `attention`)
//! and `selt-agent`'s live `preview` tool over `SELT_CLI_SOCK` / `SELT_CLI_TOKEN`.

use std::fs;
use std::io::{BufRead, BufReader, Read as _, Write as _};
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt as _;
#[cfg(unix)]
use std::os::unix::io::{AsRawFd as _, FromRawFd as _, OwnedFd};
#[cfg(unix)]
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use selt_shared::durable_write::durable_atomic_write;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::terminal::WakeCallback;

const MAX_CLI_LINE_BYTES: usize = 1024 * 1024;
const DEFAULT_CLI_TIMEOUT: Duration = Duration::from_secs(25);
const HANDOFF_CLI_TIMEOUT: Duration = Duration::from_secs(300);

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CliControlResponse {
    pub ok: bool,
    pub exit_code: i32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub data: Option<Value>,
}

impl CliControlResponse {
    pub fn ok_msg(message: impl Into<String>, data: Option<Value>) -> Self {
        Self {
            ok: true,
            exit_code: 0,
            message: Some(message.into()),
            error: None,
            data,
        }
    }

    pub fn ok_data(data: Value) -> Self {
        Self {
            ok: true,
            exit_code: 0,
            message: None,
            error: None,
            data: Some(data),
        }
    }

    pub fn err(error: impl Into<String>) -> Self {
        Self {
            ok: false,
            exit_code: 1,
            message: None,
            error: Some(error.into()),
            data: None,
        }
    }
}

#[derive(Debug)]
pub struct PendingCliCommand {
    pub command: Value,
    pub reply_tx: mpsc::Sender<CliControlResponse>,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct CliDiscoveryFile {
    socket_path: String,
    token: String,
    pid: u32,
}

#[derive(Deserialize)]
struct CliRequestEnvelope {
    token: String,
    command: Value,
}

pub fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

fn parse_file_line_col(raw: &str) -> (String, Option<usize>, Option<usize>) {
    if Path::new(raw).exists() {
        return (raw.to_string(), None, None);
    }
    let parts: Vec<&str> = raw.rsplitn(3, ':').collect();
    if parts.len() == 3
        && let (Ok(col), Ok(line)) = (parts[0].parse::<usize>(), parts[1].parse::<usize>())
        && !parts[2].is_empty()
    {
        return (parts[2].to_string(), Some(line), Some(col));
    }
    if parts.len() >= 2
        && let Ok(line) = parts[0].parse::<usize>()
    {
        let prefix = raw.rsplit_once(':').map(|(p, _)| p).unwrap_or(raw);
        if !prefix.is_empty() {
            return (prefix.to_string(), Some(line), None);
        }
    }
    (raw.to_string(), None, None)
}

pub fn cli_discovery_path(data_dir: &Path) -> PathBuf {
    data_dir.join("cli-control.json")
}

/// Discover active desktop control socket from env (`SELT_CLI_SOCK`/`SELT_CLI_TOKEN`)
/// or `<data_dir>/cli-control.json`.
pub fn discover_cli_control(data_dir: Option<&Path>) -> Option<(PathBuf, String)> {
    if let (Ok(sock), Ok(tok)) = (
        std::env::var("SELT_CLI_SOCK"),
        std::env::var("SELT_CLI_TOKEN"),
    ) {
        let s = sock.trim();
        let t = tok.trim();
        if !s.is_empty() && !t.is_empty() {
            return Some((PathBuf::from(s), t.to_string()));
        }
    }
    let dir = data_dir?;
    let raw = fs::read_to_string(cli_discovery_path(dir)).ok()?;
    let parsed: CliDiscoveryFile = serde_json::from_str(&raw).ok()?;
    if parsed.socket_path.trim().is_empty() || parsed.token.trim().is_empty() {
        return None;
    }
    let path = PathBuf::from(parsed.socket_path);
    path.exists().then_some((path, parsed.token))
}

#[cfg(unix)]
pub fn send_cli_command(
    socket_path: &Path,
    token: &str,
    command: &Value,
    timeout: Duration,
) -> Result<CliControlResponse, String> {
    let mut stream =
        UnixStream::connect(socket_path).map_err(|e| format!("CLI connect failed: {e}"))?;
    let _ = stream.set_read_timeout(Some(timeout));
    let _ = stream.set_write_timeout(Some(timeout));

    let encoded = serde_json::to_string(&json!({
        "token": token,
        "command": command,
    }))
    .map_err(|e| format!("CLI encode failed: {e}"))?;
    stream
        .write_all(format!("{encoded}\n").as_bytes())
        .and_then(|_| stream.flush())
        .map_err(|e| format!("CLI write failed: {e}"))?;

    let mut reader = BufReader::new(stream.take((MAX_CLI_LINE_BYTES + 1) as u64));
    let mut line = String::new();
    let n = reader
        .read_line(&mut line)
        .map_err(|e| format!("CLI read failed: {e}"))?;
    if n == 0 {
        return Err("Selt closed the connection without a response".to_string());
    }
    if line.len() > MAX_CLI_LINE_BYTES {
        return Err("CLI response too large".to_string());
    }
    serde_json::from_str::<CliControlResponse>(line.trim())
        .map_err(|e| format!("Invalid CLI response JSON: {e}"))
}

#[cfg(not(unix))]
pub fn send_cli_command(
    _socket_path: &Path,
    _token: &str,
    _command: &Value,
    _timeout: Duration,
) -> Result<CliControlResponse, String> {
    Err("CLI control IPC requires Unix domain sockets".to_string())
}

#[cfg(unix)]
pub(crate) fn reap_stale_unix_sockets(dir: &Path, prefix: &str) {
    use std::os::unix::fs::FileTypeExt;
    use std::os::unix::net::UnixStream;

    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if !name_str.starts_with(prefix) || !name_str.ends_with(".sock") {
            continue;
        }
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        if !ft.is_socket() {
            continue;
        }
        let path = entry.path();
        if let Err(err) = UnixStream::connect(&path)
            && matches!(
                err.kind(),
                std::io::ErrorKind::ConnectionRefused | std::io::ErrorKind::NotFound
            )
        {
            let _ = fs::remove_file(&path);
        }
    }
}

#[cfg(unix)]
pub(crate) fn create_cloexec_pipe() -> std::io::Result<(OwnedFd, OwnedFd)> {
    let mut fds = [0 as libc::c_int; 2];
    // SAFETY: `fds` is a valid 2-element array of `c_int`.
    if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: Both descriptors were just created by `pipe`; set `FD_CLOEXEC` so child
    // processes never inherit our internal wake pipe, then wrap in `OwnedFd`.
    unsafe {
        libc::fcntl(fds[0], libc::F_SETFD, libc::FD_CLOEXEC);
        libc::fcntl(fds[1], libc::F_SETFD, libc::FD_CLOEXEC);
        Ok((OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])))
    }
}

/// Block with zero idle wakeups until either `listener` has a pending connection (`Ok(true)`)
/// or `wake_read` signals shutdown (`Ok(false)`). `listener` remains blocking so accepted
/// sockets on macOS never inherit `O_NONBLOCK`.
#[cfg(unix)]
pub(crate) fn wait_for_accept_or_shutdown(
    listener: &UnixListener,
    wake_read: &OwnedFd,
    stop: &AtomicBool,
) -> bool {
    let mut pfds = [
        libc::pollfd {
            fd: listener.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        },
        libc::pollfd {
            fd: wake_read.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        },
    ];
    while !stop.load(Ordering::Acquire) {
        pfds[0].revents = 0;
        pfds[1].revents = 0;
        // SAFETY: `pfds` points to 2 valid `pollfd` entries for live descriptors.
        let rc = unsafe { libc::poll(pfds.as_mut_ptr(), 2, -1) };
        if rc < 0 {
            let err = std::io::Error::last_os_error();
            if err.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return false;
        }
        if stop.load(Ordering::Acquire)
            || (pfds[1].revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR | libc::POLLNVAL))
                != 0
        {
            return false;
        }
        if (pfds[0].revents & libc::POLLIN) != 0 {
            return true;
        }
        if (pfds[0].revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL)) != 0 {
            return false;
        }
    }
    false
}

pub struct CliControlServer {
    socket_path: PathBuf,
    discovery_path: Option<PathBuf>,
    token: String,
    stop: Arc<AtomicBool>,
    #[cfg(unix)]
    wake_write: Option<OwnedFd>,
    inbox: Arc<Mutex<Vec<PendingCliCommand>>>,
    thread: Option<JoinHandle<()>>,
}

impl CliControlServer {
    #[cfg(unix)]
    pub fn bind(
        socket_path: PathBuf,
        discovery_dir: Option<&Path>,
        waker: Option<WakeCallback>,
    ) -> Result<Self, String> {
        if let Some(parent) = socket_path.parent() {
            fs::create_dir_all(parent)
                .map_err(|e| format!("Failed to create CLI socket dir: {e}"))?;
            reap_stale_unix_sockets(parent, "selt-cli-");
        }
        let _ = fs::remove_file(&socket_path);
        let listener = UnixListener::bind(&socket_path)
            .map_err(|e| format!("Failed to bind CLI control socket: {e}"))?;
        let _ = fs::set_permissions(&socket_path, fs::Permissions::from_mode(0o600));

        let token = format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple());
        let discovery_path = discovery_dir.map(|dir| {
            let _ = fs::create_dir_all(dir);
            let p = cli_discovery_path(dir);
            let meta = CliDiscoveryFile {
                socket_path: socket_path.to_string_lossy().into_owned(),
                token: token.clone(),
                pid: std::process::id(),
            };
            if let Ok(bytes) = serde_json::to_vec_pretty(&meta) {
                let _ = durable_atomic_write(&p, &bytes);
            }
            p
        });

        let (wake_read, wake_write) =
            create_cloexec_pipe().map_err(|e| format!("Failed to create CLI wake pipe: {e}"))?;
        let stop = Arc::new(AtomicBool::new(false));
        let inbox: Arc<Mutex<Vec<PendingCliCommand>>> = Arc::new(Mutex::new(Vec::new()));
        let stop_bg = Arc::clone(&stop);
        let inbox_bg = Arc::clone(&inbox);
        let tok_bg = token.clone();

        let thread = thread::Builder::new()
            .name("selt-cli-control".to_string())
            .spawn(move || {
                while wait_for_accept_or_shutdown(&listener, &wake_read, &stop_bg) {
                    match listener.accept() {
                        Ok((stream, _)) => {
                            if stop_bg.load(Ordering::Acquire) {
                                break;
                            }
                            let tok_c = tok_bg.clone();
                            let inbox_c = Arc::clone(&inbox_bg);
                            let waker_c = waker.clone();
                            let _ = thread::Builder::new()
                                .name("selt-cli-client".to_string())
                                .spawn(move || {
                                    handle_cli_client(stream, &tok_c, &inbox_c, waker_c.as_ref());
                                });
                        }
                        Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
                        Err(_) => break,
                    }
                }
            })
            .map_err(|e| format!("Failed to spawn CLI control server: {e}"))?;

        Ok(Self {
            socket_path,
            discovery_path,
            token,
            stop,
            wake_write: Some(wake_write),
            inbox,
            thread: Some(thread),
        })
    }

    #[cfg(not(unix))]
    pub fn bind(
        _socket_path: PathBuf,
        _discovery_dir: Option<&Path>,
        _waker: Option<WakeCallback>,
    ) -> Result<Self, String> {
        Err("CLI control server requires Unix domain sockets".to_string())
    }

    pub fn socket_path(&self) -> &Path {
        &self.socket_path
    }

    pub fn token(&self) -> &str {
        &self.token
    }

    pub fn drain(&self) -> Vec<PendingCliCommand> {
        self.inbox
            .lock()
            .map(|mut g| std::mem::take(&mut *g))
            .unwrap_or_default()
    }
}

impl Drop for CliControlServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        #[cfg(unix)]
        self.wake_write.take();
        if let Some(h) = self.thread.take() {
            let _ = h.join();
        }
        let _ = fs::remove_file(&self.socket_path);
        if let Some(ref disc) = self.discovery_path
            && let Ok(raw) = fs::read_to_string(disc)
            && let Ok(parsed) = serde_json::from_str::<CliDiscoveryFile>(&raw)
            && parsed.socket_path == self.socket_path.to_string_lossy()
            && constant_time_eq(parsed.token.as_bytes(), self.token.as_bytes())
        {
            let _ = fs::remove_file(disc);
        }
    }
}

#[cfg(unix)]
fn write_response(stream: &mut UnixStream, resp: &CliControlResponse) {
    if let Ok(encoded) = serde_json::to_string(resp) {
        let _ = stream.write_all(encoded.as_bytes());
        let _ = stream.write_all(b"\n");
        let _ = stream.flush();
    }
}

#[cfg(unix)]
fn handle_cli_client(
    mut stream: UnixStream,
    expected_token: &str,
    inbox: &Arc<Mutex<Vec<PendingCliCommand>>>,
    waker: Option<&WakeCallback>,
) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(3)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
    let Ok(reader_stream) = stream.try_clone() else {
        return;
    };
    let mut reader = BufReader::new(reader_stream.take((MAX_CLI_LINE_BYTES + 1) as u64));
    let mut line = String::new();
    match reader.read_line(&mut line) {
        Ok(0) => return,
        Ok(_) if line.len() > MAX_CLI_LINE_BYTES => {
            write_response(
                &mut stream,
                &CliControlResponse::err("CLI payload too large"),
            );
            return;
        }
        Ok(_) => {}
        Err(e) => {
            write_response(
                &mut stream,
                &CliControlResponse::err(format!("CLI read failed: {e}")),
            );
            return;
        }
    }

    let env: CliRequestEnvelope = match serde_json::from_str(line.trim()) {
        Ok(e) => e,
        Err(e) => {
            write_response(
                &mut stream,
                &CliControlResponse::err(format!("Malformed CLI payload: {e}")),
            );
            return;
        }
    };
    if !constant_time_eq(env.token.as_bytes(), expected_token.as_bytes()) {
        write_response(
            &mut stream,
            &CliControlResponse::err("Unauthorized CLI control token"),
        );
        return;
    }

    let is_long_wait = (env.command.get("type").and_then(Value::as_str) == Some("preview")
        && env.command.get("action").and_then(Value::as_str) == Some("handoff"))
        || (env.command.get("type").and_then(Value::as_str) == Some("verify")
            && env.command.get("wait").and_then(Value::as_bool) == Some(true));
    let timeout = if is_long_wait {
        HANDOFF_CLI_TIMEOUT
    } else if env.command.get("type").and_then(Value::as_str) == Some("secret")
        && env.command.get("action").and_then(Value::as_str) == Some("exec")
    {
        let secs = env
            .command
            .get("timeoutS")
            .or_else(|| env.command.get("timeout_s"))
            .and_then(Value::as_u64)
            .unwrap_or(60)
            .clamp(1, 300);
        Duration::from_secs(secs + 15)
    } else {
        DEFAULT_CLI_TIMEOUT
    };

    let (reply_tx, reply_rx) = mpsc::channel();
    if let Ok(mut guard) = inbox.lock() {
        guard.push(PendingCliCommand {
            command: env.command,
            reply_tx,
        });
    }
    if let Some(wake) = waker {
        wake();
    }

    let resp = match reply_rx.recv_timeout(timeout) {
        Ok(r) => r,
        Err(mpsc::RecvTimeoutError::Timeout) => {
            CliControlResponse::err("Timed out waiting for Selt desktop response")
        }
        Err(mpsc::RecvTimeoutError::Disconnected) => {
            CliControlResponse::err("Selt desktop closed before replying")
        }
    };
    write_response(&mut stream, &resp);
}

/// Parse `selt open|verify|preview|attention ...` CLI subcommand arguments into
/// a canonical JSON command for `CliControlServer`. Returns `None` when the
/// arguments represent normal GUI launch (including `--snap`/`--tree` or a folder path).
pub fn parse_cli_subcommand(args: &[String]) -> Option<Result<Value, String>> {
    let sub = args.first()?.as_str();
    match sub {
        "open" => {
            let mut raw = ".";
            let mut no_focus = false;
            for arg in args.iter().skip(1) {
                if arg == "--no-focus" {
                    no_focus = true;
                } else if !arg.starts_with('-') && raw == "." {
                    raw = arg.as_str();
                }
            }
            let (raw_path, line, col) = parse_file_line_col(raw);
            let path = PathBuf::from(&raw_path);
            let abs = if path.is_absolute() {
                path
            } else {
                std::env::current_dir()
                    .map(|d| d.join(path))
                    .unwrap_or_else(|_| PathBuf::from(raw_path))
            };
            let mut obj = serde_json::Map::new();
            obj.insert("type".into(), json!("open"));
            obj.insert("path".into(), json!(abs.to_string_lossy().to_string()));
            if let Some(l) = line {
                obj.insert("line".into(), json!(l));
            }
            if let Some(c) = col {
                obj.insert("col".into(), json!(c));
            }
            if no_focus {
                obj.insert("noFocus".into(), json!(true));
            }
            Some(Ok(Value::Object(obj)))
        }
        "verify" => {
            let wait = args.iter().skip(1).any(|a| a == "--wait");
            let json_out = args.iter().skip(1).any(|a| a == "--json");
            Some(Ok(
                json!({ "type": "verify", "wait": wait, "json": json_out }),
            ))
        }
        "attention" => Some(Ok(json!({ "type": "attention" }))),
        "preview" => {
            let first = args.get(1).map(String::as_str).unwrap_or("status");
            let mut cmd = serde_json::Map::new();
            cmd.insert("type".into(), json!("preview"));
            // Shorthand `selt preview http://localhost:3000`
            if first.starts_with("http://") || first.starts_with("https://") {
                cmd.insert("action".into(), json!("open"));
                cmd.insert("url".into(), json!(first));
                return Some(Ok(Value::Object(cmd)));
            }
            let action = first;
            cmd.insert("action".into(), json!(action));
            let mut pos: Vec<&str> = Vec::new();
            let mut i = 2;
            while i < args.len() {
                match args[i].as_str() {
                    "--preview-id" if i + 1 < args.len() => {
                        cmd.insert("previewId".into(), json!(args[i + 1]));
                        i += 2;
                    }
                    "--selector" if i + 1 < args.len() => {
                        cmd.insert("selector".into(), json!(args[i + 1]));
                        i += 2;
                    }
                    "--clear-errors" => {
                        cmd.insert("clearErrors".into(), json!(true));
                        i += 1;
                    }
                    "--new-tab" if action == "open" => {
                        cmd.insert("newTab".into(), json!(true));
                        i += 1;
                    }
                    "--all" if action == "close" => {
                        cmd.insert("all".into(), json!(true));
                        i += 1;
                    }
                    "--clear" => {
                        cmd.insert("clear".into(), json!(true));
                        i += 1;
                    }
                    "--compact" => {
                        cmd.insert("compact".into(), json!(true));
                        i += 1;
                    }
                    "--interactive" => {
                        cmd.insert("interactive".into(), json!(true));
                        i += 1;
                    }
                    "--urls" => {
                        cmd.insert("urls".into(), json!(true));
                        i += 1;
                    }
                    other => {
                        pos.push(other);
                        i += 1;
                    }
                }
            }
            match action {
                "open" => {
                    let Some(url) = pos.first() else {
                        return Some(Err("Usage: selt preview open <url>".into()));
                    };
                    cmd.insert("url".into(), json!(url));
                }
                "viewport" => {
                    let Some(vp) = pos.first() else {
                        return Some(Err(
                            "Usage: selt preview viewport <desktop|tablet|mobile>".into()
                        ));
                    };
                    cmd.insert("viewport".into(), json!(vp));
                }
                "click" | "hover" => {
                    let Some(sel) = pos.first() else {
                        return Some(Err(format!("Usage: selt preview {action} <selector>")));
                    };
                    cmd.insert("selector".into(), json!(sel));
                }
                "fill" | "type" => {
                    let (Some(sel), Some(txt)) = (pos.first(), pos.get(1)) else {
                        return Some(Err(format!(
                            "Usage: selt preview {action} <selector> <text>"
                        )));
                    };
                    cmd.insert("selector".into(), json!(sel));
                    cmd.insert("text".into(), json!(txt));
                }
                "press" => {
                    let Some(key) = pos.first() else {
                        return Some(Err("Usage: selt preview press <key>".into()));
                    };
                    cmd.insert("key".into(), json!(key));
                    if let Some(sel) = pos.get(1) {
                        cmd.insert("selector".into(), json!(sel));
                    }
                }
                "get" => {
                    let Some(prop) = pos.first() else {
                        return Some(Err(
                            "Usage: selt preview get <text|html|value|title|url> [selector]".into(),
                        ));
                    };
                    cmd.insert("property".into(), json!(prop));
                    if let Some(sel) = pos.get(1) {
                        cmd.insert("selector".into(), json!(sel));
                    }
                }
                "wait" => {
                    if let Some(arg) = pos.first() {
                        if let Ok(ms) = arg.parse::<u64>() {
                            cmd.insert("ms".into(), json!(ms));
                        } else {
                            cmd.insert("selector".into(), json!(arg));
                        }
                    }
                }
                "scroll" => {
                    if let Some(dir) = pos.first() {
                        cmd.insert("direction".into(), json!(dir));
                    }
                    if let Some(amt) = pos.get(1).and_then(|s| s.parse::<i32>().ok()) {
                        cmd.insert("amount".into(), json!(amt));
                    }
                }
                "logs" => {
                    if let Some(kind) = pos.first() {
                        cmd.insert("kind".into(), json!(kind));
                    }
                }
                "handoff" => {
                    let reason = pos.join(" ");
                    if reason.trim().is_empty() {
                        return Some(Err("Usage: selt preview handoff <reason>".into()));
                    }
                    cmd.insert("reason".into(), json!(reason));
                }
                _ => {
                    if let Some(sel) = pos.first()
                        && !cmd.contains_key("selector")
                    {
                        cmd.insert("selector".into(), json!(sel));
                    }
                }
            }
            Some(Ok(Value::Object(cmd)))
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cli_server_authenticates_dispatches_and_parses_subcommands() {
        let dir = std::env::temp_dir().join(format!("selt-cli-srv-{}", Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        let sock = PathBuf::from(format!("/tmp/selt-cli-ut-{}.sock", std::process::id()));
        let srv = CliControlServer::bind(sock.clone(), Some(&dir), None).unwrap();

        let (disc_sock, disc_tok) = discover_cli_control(Some(&dir)).unwrap();
        assert_eq!(disc_sock, sock);
        assert_eq!(disc_tok, srv.token());

        // Unauthorized token rejected immediately without hitting desktop inbox.
        let unauth = send_cli_command(
            &sock,
            "wrong-token",
            &json!({ "type": "attention" }),
            Duration::from_secs(2),
        )
        .unwrap();
        assert!(!unauth.ok);
        assert_eq!(unauth.exit_code, 1);

        // Authorized request arrives in inbox and receives reply.
        let sock_c = sock.clone();
        let tok_c = srv.token().to_string();
        let client = thread::spawn(move || {
            send_cli_command(
                &sock_c,
                &tok_c,
                &json!({ "type": "attention" }),
                Duration::from_secs(3),
            )
            .unwrap()
        });

        let mut received = None;
        for _ in 0..80 {
            let batch = srv.drain();
            if let Some(cmd) = batch.into_iter().next() {
                received = Some(cmd);
                break;
            }
            thread::sleep(Duration::from_millis(15));
        }
        let cmd = received.expect("server should receive pending CLI command");
        assert_eq!(cmd.command["type"], "attention");
        let _ = cmd.reply_tx.send(CliControlResponse::ok_msg(
            "0 attention items",
            Some(json!([])),
        ));

        let resp = client.join().unwrap();
        assert!(resp.ok);
        assert_eq!(resp.exit_code, 0);
        assert_eq!(resp.message.as_deref(), Some("0 attention items"));

        assert!(parse_cli_subcommand(&["open".into(), "src/main.rs".into()]).is_some());
        assert!(parse_cli_subcommand(&["verify".into()]).is_some());
        assert!(parse_cli_subcommand(&["attention".into()]).is_some());
        assert!(parse_cli_subcommand(&["--snap".into(), "/tmp/a.png".into()]).is_none());

        drop(srv);
        assert!(!cli_discovery_path(&dir).exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn cli_server_drop_preserves_newer_discovery_file() {
        let dir = std::env::temp_dir().join(format!("selt-cli-disc-{}", Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        let sock1 = PathBuf::from(format!("/tmp/selt-cli-ut-1-{}.sock", std::process::id()));
        let sock2 = PathBuf::from(format!("/tmp/selt-cli-ut-2-{}.sock", std::process::id()));

        let srv1 = CliControlServer::bind(sock1, Some(&dir), None).unwrap();
        let srv2 = CliControlServer::bind(sock2.clone(), Some(&dir), None).unwrap();

        // Dropping the older server must NOT unlink the newer server's cli-control.json.
        drop(srv1);
        let (disc_sock, disc_tok) =
            discover_cli_control(Some(&dir)).expect("newer discovery file must remain intact");
        assert_eq!(disc_sock, sock2);
        assert_eq!(disc_tok, srv2.token());

        // Dropping the owning server unlinks its own cli-control.json.
        drop(srv2);
        assert!(!cli_discovery_path(&dir).exists());
        let _ = fs::remove_dir_all(&dir);
    }
}
