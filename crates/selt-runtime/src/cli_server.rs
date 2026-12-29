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
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use selt_shared::durable_write::durable_atomic_write;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::terminal::WakeCallback;

const MAX_CLI_LINE_BYTES: usize = 1024 * 1024;
const MAX_CLI_STDIN_BYTES: usize = 128 * 1024;
const MAX_CONCURRENT_CLI_CLIENTS: usize = 32;
const DEFAULT_CLI_TIMEOUT: Duration = Duration::from_secs(25);
const HANDOFF_CLI_TIMEOUT: Duration = Duration::from_secs(300);
const CLIENT_TIMEOUT_MARGIN: Duration = Duration::from_secs(3);
#[cfg(unix)]
static NEXT_HANDOFF_REQUEST_ID: AtomicU64 = AtomicU64::new(1);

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

pub use selt_shared::constant_time_eq;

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

fn discover_cli_control_with_env(
    data_dir: Option<&Path>,
    env_sock: Option<&str>,
    env_tok: Option<&str>,
) -> Option<(PathBuf, String)> {
    if let (Some(sock), Some(tok)) = (env_sock, env_tok) {
        let s = sock.trim();
        let t = tok.trim();
        if !s.is_empty() && !t.is_empty() && Path::new(s).exists() {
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

/// Discover active desktop control socket from env (`SELT_CLI_SOCK`/`SELT_CLI_TOKEN`)
/// or `<data_dir>/cli-control.json`.
pub fn discover_cli_control(data_dir: Option<&Path>) -> Option<(PathBuf, String)> {
    let env_sock = std::env::var("SELT_CLI_SOCK").ok();
    let env_tok = std::env::var("SELT_CLI_TOKEN").ok();
    discover_cli_control_with_env(data_dir, env_sock.as_deref(), env_tok.as_deref())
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
    // Allow a small margin beyond the server timeout so the server's structured timeout
    // response arrives before the client socket read times out.
    let sock_timeout = timeout.saturating_add(CLIENT_TIMEOUT_MARGIN);
    let _ = stream.set_read_timeout(Some(sock_timeout));
    let _ = stream.set_write_timeout(Some(sock_timeout));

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

#[cfg(unix)]
fn is_world_writable_dir(dir: &Path) -> bool {
    let Ok(meta) = fs::metadata(dir) else {
        return false;
    };
    meta.is_dir() && (meta.permissions().mode() & 0o002) != 0
}

#[cfg(unix)]
fn create_exclusive_socket_dir() -> Result<PathBuf, String> {
    use std::os::unix::fs::DirBuilderExt as _;

    let pid = std::process::id();
    for _ in 0..16 {
        let short = &Uuid::new_v4().simple().to_string()[..8];
        let dir = PathBuf::from(format!("/tmp/selt-cli-{pid}-{short}"));
        let mut builder = fs::DirBuilder::new();
        builder.mode(0o700);
        match builder.create(&dir) {
            Ok(()) => {
                // Ensure exact 0o700 regardless of process umask.
                let _ = fs::set_permissions(&dir, fs::Permissions::from_mode(0o700));
                return Ok(dir);
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(format!("Failed to create exclusive CLI socket dir: {e}")),
        }
    }
    Err("Failed to allocate unique CLI socket directory".to_string())
}

#[cfg(unix)]
fn is_unix_stream_disconnected(stream: &UnixStream) -> bool {
    let mut pfd = libc::pollfd {
        fd: stream.as_raw_fd(),
        events: libc::POLLIN | libc::POLLHUP | libc::POLLERR,
        revents: 0,
    };
    // SAFETY: `pfd` points to a valid `pollfd` for the live socket fd.
    let rc = unsafe { libc::poll(&mut pfd, 1, 0) };
    if rc <= 0 {
        return false;
    }
    if (pfd.revents & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL)) != 0 {
        return true;
    }
    if (pfd.revents & libc::POLLIN) != 0 {
        let mut byte = [0u8; 1];
        // SAFETY: `byte` is a 1-byte writable buffer; MSG_PEEK | MSG_DONTWAIT does not consume data.
        let n = unsafe {
            libc::recv(
                stream.as_raw_fd(),
                byte.as_mut_ptr().cast(),
                1,
                libc::MSG_PEEK | libc::MSG_DONTWAIT,
            )
        };
        return n == 0;
    }
    false
}

struct ActiveClientGuard(Arc<AtomicUsize>);

impl Drop for ActiveClientGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

pub struct CliControlServer {
    socket_path: PathBuf,
    owned_socket_dir: Option<PathBuf>,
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
        let needs_private_dir = socket_path.to_string_lossy().len() > 96
            || socket_path.parent().is_some_and(is_world_writable_dir);
        let (socket_path, owned_socket_dir) = if needs_private_dir {
            let dir = create_exclusive_socket_dir()?;
            (dir.join("s.sock"), Some(dir))
        } else {
            if let Some(parent) = socket_path.parent() {
                fs::create_dir_all(parent)
                    .map_err(|e| format!("Failed to create CLI socket dir: {e}"))?;
                reap_stale_unix_sockets(parent, "selt-cli-");
            }
            (socket_path, None)
        };
        let _ = fs::remove_file(&socket_path);
        let listener = match UnixListener::bind(&socket_path) {
            Ok(l) => l,
            Err(e) => {
                if let Some(ref dir) = owned_socket_dir {
                    let _ = fs::remove_dir_all(dir);
                }
                return Err(format!("Failed to bind CLI control socket: {e}"));
            }
        };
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
        let active_clients = Arc::new(AtomicUsize::new(0));
        let inbox: Arc<Mutex<Vec<PendingCliCommand>>> = Arc::new(Mutex::new(Vec::new()));
        let stop_bg = Arc::clone(&stop);
        let inbox_bg = Arc::clone(&inbox);
        let tok_bg = token.clone();

        let thread = thread::Builder::new()
            .name("selt-cli-control".to_string())
            .spawn(move || {
                while wait_for_accept_or_shutdown(&listener, &wake_read, &stop_bg) {
                    match listener.accept() {
                        Ok((mut stream, _)) => {
                            if stop_bg.load(Ordering::Acquire) {
                                break;
                            }
                            let acquired = active_clients
                                .try_update(Ordering::AcqRel, Ordering::Acquire, |n| {
                                    (n < MAX_CONCURRENT_CLI_CLIENTS).then_some(n + 1)
                                })
                                .is_ok();
                            if !acquired {
                                let _ = stream.set_write_timeout(Some(Duration::from_millis(200)));
                                write_response(
                                    &mut stream,
                                    &CliControlResponse::err(
                                        "Too many concurrent CLI connections; try again",
                                    ),
                                );
                                continue;
                            }
                            let guard = ActiveClientGuard(Arc::clone(&active_clients));
                            let tok_c = tok_bg.clone();
                            let inbox_c = Arc::clone(&inbox_bg);
                            let waker_c = waker.clone();
                            if thread::Builder::new()
                                .name("selt-cli-client".to_string())
                                .spawn(move || {
                                    let _guard = guard;
                                    handle_cli_client(stream, &tok_c, &inbox_c, waker_c.as_ref());
                                })
                                .is_err()
                            {
                                // `guard` was moved into closure; nothing extra needed if dropped on Err.
                            }
                        }
                        Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
                        Err(_) => break,
                    }
                }
            })
            .map_err(|e| format!("Failed to spawn CLI control server: {e}"))?;

        Ok(Self {
            socket_path,
            owned_socket_dir,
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
        if let Some(ref dir) = self.owned_socket_dir {
            let _ = fs::remove_dir_all(dir);
        }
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

    let mut command = env.command;
    let is_handoff = command.get("type").and_then(Value::as_str) == Some("preview")
        && command.get("action").and_then(Value::as_str) == Some("handoff");
    let handoff_request_id = is_handoff.then(|| {
        let id = NEXT_HANDOFF_REQUEST_ID.fetch_add(1, Ordering::Relaxed);
        if let Some(obj) = command.as_object_mut() {
            obj.insert("handoffRequestId".into(), json!(id));
        }
        id
    });
    let handoff_preview_id = is_handoff.then(|| {
        command
            .get("previewId")
            .or_else(|| command.get("preview_id"))
            .and_then(Value::as_str)
            .map(str::to_string)
    });
    let is_long_wait = is_handoff
        || (command.get("type").and_then(Value::as_str) == Some("verify")
            && command.get("wait").and_then(Value::as_bool) == Some(true));
    let timeout = if is_long_wait {
        HANDOFF_CLI_TIMEOUT
    } else if command.get("type").and_then(Value::as_str) == Some("secret")
        && command.get("action").and_then(Value::as_str) == Some("exec")
    {
        let secs = command
            .get("timeoutS")
            .or_else(|| command.get("timeout_s"))
            .and_then(Value::as_u64)
            .unwrap_or(60)
            .clamp(1, 300);
        Duration::from_secs(secs + 15)
    } else if command.get("type").and_then(Value::as_str) == Some("preview")
        && command.get("action").and_then(Value::as_str) == Some("wait")
    {
        let ms = command.get("ms").and_then(Value::as_u64).unwrap_or(0);
        let timeout_ms = command
            .get("timeoutMs")
            .or_else(|| command.get("timeout_ms"))
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let derived = Duration::from_millis(ms.max(timeout_ms).min(60_000) + 6_000);
        derived.max(DEFAULT_CLI_TIMEOUT)
    } else if command.get("type").and_then(Value::as_str) == Some("preview")
        && command.get("action").and_then(Value::as_str) == Some("batch")
    {
        Duration::from_millis(selt_computer::BATCH_CLI_SERVER_TIMEOUT_MS)
    } else {
        DEFAULT_CLI_TIMEOUT
    };

    let (reply_tx, reply_rx) = mpsc::channel();
    if let Ok(mut guard) = inbox.lock() {
        guard.push(PendingCliCommand { command, reply_tx });
    }
    if let Some(wake) = waker {
        wake();
    }

    let send_cancel_handoff = |preview_id: Option<String>, request_id: Option<u64>| {
        let (dummy_tx, _) = mpsc::channel();
        let mut cancel_cmd = serde_json::Map::new();
        cancel_cmd.insert("type".into(), json!("cancel_handoff"));
        cancel_cmd.insert("cmd".into(), json!("cancel_handoff"));
        if let Some(id) = request_id {
            cancel_cmd.insert("handoffRequestId".into(), json!(id));
        }
        if let Some(pid) = preview_id {
            cancel_cmd.insert("previewId".into(), json!(pid));
        }
        if let Ok(mut guard) = inbox.lock() {
            guard.push(PendingCliCommand {
                command: Value::Object(cancel_cmd),
                reply_tx: dummy_tx,
            });
        }
        if let Some(wake) = waker {
            wake();
        }
    };

    let resp = if is_handoff {
        let deadline = Instant::now() + timeout;
        loop {
            let Some(rem) = deadline.checked_duration_since(Instant::now()) else {
                send_cancel_handoff(handoff_preview_id.flatten(), handoff_request_id);
                break CliControlResponse::err("Timed out waiting for Selt desktop response");
            };
            let slice = rem.min(Duration::from_millis(200));
            match reply_rx.recv_timeout(slice) {
                Ok(r) => break r,
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    if is_unix_stream_disconnected(&stream) {
                        send_cancel_handoff(handoff_preview_id.flatten(), handoff_request_id);
                        return;
                    }
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    break CliControlResponse::err("Selt desktop closed before replying");
                }
            }
        }
    } else {
        match reply_rx.recv_timeout(timeout) {
            Ok(r) => r,
            Err(mpsc::RecvTimeoutError::Timeout) => {
                CliControlResponse::err("Timed out waiting for Selt desktop response")
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                CliControlResponse::err("Selt desktop closed before replying")
            }
        }
    };
    write_response(&mut stream, &resp);
}

/// Parse `selt open|verify|preview|attention|board|sessions|handoff ...` CLI subcommand
/// arguments into a canonical JSON command for `CliControlServer`. Returns `None` ONLY when
/// the arguments represent a legitimate GUI launch (empty args, `--project`, `--snap`,
/// `--scene`, `--tree`, `--size`, or macOS LaunchServices `-psn_*`).
pub const CLI_USAGE: &str = "Usage:\n  selt open <path[:line[:col]]> [--no-focus]\n  selt handoff [--target <agent|claude|codex|grok|gemini|agy|muse>] [--model <id>] [--effort <off|low|medium|high|max>] [--title <title>] [--no-focus] [--no-notify] [--path <p>]... [--cwd <dir>] [--json] (--stdin | <prompt...>)\n  selt sessions (list|read|search|send|close|spawn) ...\n  selt board (read|post|delete|task|dispatch) ...\n  selt claims (list|acquire|release) ...\n  selt inbox [--peek] [--json]\n  selt preview ...\n  selt verify [--wait] [--json]\n  selt attention\n  selt tools [--json | --skill [name] | --install-skill]\n  selt --help | --version";
const BOARD_USAGE: &str = "Usage:\n  selt board read [--json] [--topic <t>] [--kind <k>]\n  selt board post [--topic <t>] [--kind <k>] [--expected-revision <n>] [--notify <tid>]... [--broadcast | --no-broadcast] [--json] (--stdin | <message...>)\n  selt board delete (--id <note-id> | --topic <t>) [--json]\n  selt board task add [--id <id>] [--path <p>]... [--depends-on <id>]... [--invariant <text>]... [--model <m>] [--reviewer-target <t>] [--reviewer-model <m>] [--replace] [--json] (--tasks-json <json> | --stdin | <text...>)\n  selt board task claim (--id <id> | --index <n> | --text <t>) [--json]\n  selt board task claim-next [--json]\n  selt board task wait --task-id <id>... [--mode all|any] [--until done|review] [--reason <r>] [--json]\n  selt board task review (--id <id> | --index <n> | --text <t>) [--reviewer <tid>] [--json] [--stdin | <summary...>]\n  selt board task complete (--id <id> | --index <n> | --text <t>) [--outcome done|reopen|blocked] [--reason <r>] [--message <m>] [--notify-on-done | --no-notify-on-done] [--json]\n  selt board task dispatch [--target <agent|claude|codex|grok|gemini|agy|muse>] [--id <id> | --index <n> | --text <t>] [--model <m>] [--effort <e>] [--focus] [--json]\n  selt board dispatch [same flags as 'selt board task dispatch']";
const CLAIMS_USAGE: &str = "Usage:\n  selt claims list [--json]\n  selt claims acquire [--reason <r>] [--json] <path>...\n  selt claims release [--json] [path...]";
const INBOX_USAGE: &str = "Usage:\n  selt inbox [--peek] [--json]";
const HANDOFF_USAGE: &str = "Usage:\n  selt handoff [--target <agent|claude|codex|grok|gemini|agy|muse>] [--provider <id>] [--model <id>] [--effort <off|low|medium|high|max>] [--title <title>] [--no-focus] [--no-notify] [--path <p>]... [--cwd <dir>] [--json] (--stdin | <prompt...>)\n  selt sessions spawn [same flags] (--stdin | <prompt...>)";
const SESSIONS_USAGE: &str = "Usage:\n  selt sessions list [--json]\n  selt sessions read (<session-id> | --session <id> | --terminal <id>) [--limit <n>] [--offset <n>] [--include-tool-results] [--json]\n  selt sessions search <query...> [--limit <n>] [--json]\n  selt sessions send (--terminal <id> | --session <id>) [--notify-on-done] (--stdin | <message...>)\n  selt sessions spawn [--target <agent|claude|codex|grok|gemini|agy|muse>] [--model <id>] [--effort <off|low|medium|high|max>] [--title <title>] [--no-focus] [--no-notify] [--path <p>]... [--cwd <dir>] [--json] (--stdin | <prompt...>)\n  selt sessions close (--terminal <id> | --session <id>) [--force]";
const PREVIEW_USAGE: &str = "Usage:\n  selt preview [open] <url> [--new-tab] [--clear-errors] [--preview-id <id>]\n  selt preview [status|reload|back|forward|close] [--preview-id <id>] [--all] [--clear-errors] [--expected-origin <origin>]\n  selt preview screenshot [--format png|jpeg] [--full-scale] [--selector <sel> | --rect <x,y,w,h>] [--preview-id <id>]\n  selt preview snapshot [--interactive] [--compact] [--urls] [--delta] [--selector <sel>] [--preview-id <id>]\n  selt preview click (<selector> | --x <px> --y <px>) [--button left|middle|right] [--clicks 1..3] [--preview-id <id>]\n  selt preview hover (<selector> | --x <px> --y <px>) [--preview-id <id>]\n  selt preview drag --from-x <px> --from-y <px> --to-x <px> --to-y <px> [--steps 2..30] [--preview-id <id>]\n  selt preview batch (--steps-json '[...]' | --stdin) [--observe delta|snapshot|screenshot|foveated|snapshot_and_screenshot|none] [--abort-on-no-effect] [--preview-id <id>]\n  selt preview (fill|type) <selector> <text> [--preview-id <id>]\n  selt preview press <key> [selector] [--preview-id <id>]\n  selt preview select_option <selector> (--value <v> | --label <l>) [--preview-id <id>]\n  selt preview get <text|html|value|title|url> [selector] [--preview-id <id>]\n  selt preview wait (<ms>|<selector>|--text <t>|--url-contains <u>) [--state visible|hidden|detached] [--timeout-ms <ms>]\n  selt preview scroll <up|down|left|right|top|bottom> [px] [--selector <sel>]\n  selt preview viewport <desktop|tablet|mobile> [--preview-id <id>]\n  selt preview logs [all|console|network|errors] [--clear] [--preview-id <id>]\n  selt preview handoff <reason> [--preview-id <id>]";

fn split_flag(arg: &str) -> (&str, Option<&str>) {
    match arg.split_once('=') {
        Some((flag, val)) if flag.starts_with("--") => (flag, Some(val)),
        _ => (arg, None),
    }
}

fn take_flag_value<'a>(
    args: &'a [String],
    i: &mut usize,
    flag: &str,
    inline: Option<&'a str>,
) -> Result<&'a str, String> {
    if let Some(val) = inline {
        *i += 1;
        return Ok(val);
    }
    let Some(val) = args.get(*i + 1).map(String::as_str) else {
        return Err(format!("Missing value for {flag}"));
    };
    *i += 2;
    Ok(val)
}

fn resolve_message_arg<F: FnOnce() -> Result<String, String>>(
    use_stdin: bool,
    pos: Vec<&str>,
    usage: &str,
    read_stdin: F,
) -> Result<String, String> {
    if use_stdin && !pos.is_empty() {
        return Err(format!(
            "Cannot combine --stdin with positional message arguments\n{usage}"
        ));
    }
    let raw = if use_stdin {
        read_stdin()?
    } else {
        pos.join(" ")
    };
    if raw.trim().is_empty() {
        return Err(format!("Message must not be empty\n{usage}"));
    }
    Ok(raw)
}

fn parse_board_subcommand<F: FnOnce() -> Result<String, String>>(
    args: &[String],
    read_stdin: F,
) -> Result<Value, String> {
    let Some(action) = args.get(1).map(String::as_str) else {
        return Err(BOARD_USAGE.to_string());
    };
    match action {
        "-h" | "--help" => Err(BOARD_USAGE.to_string()),
        "read" => {
            let mut want_json = false;
            let mut topic: Option<&str> = None;
            let mut kind: Option<&str> = None;
            let mut i = 2;
            while i < args.len() {
                let (flag, inline) = split_flag(&args[i]);
                match flag {
                    "-h" | "--help" => return Err(BOARD_USAGE.to_string()),
                    "--json" if inline.is_none() => {
                        want_json = true;
                        i += 1;
                    }
                    "--topic" => {
                        topic = Some(take_flag_value(args, &mut i, flag, inline)?);
                    }
                    "--kind" => {
                        kind = Some(take_flag_value(args, &mut i, flag, inline)?);
                    }
                    other => {
                        return Err(format!(
                            "Unknown argument for 'selt board read': {other}\n{BOARD_USAGE}"
                        ));
                    }
                }
            }
            let mut obj = serde_json::Map::new();
            obj.insert("type".into(), json!("plan_board_read"));
            obj.insert("json".into(), json!(want_json));
            if let Some(t) = topic {
                obj.insert("topic".into(), json!(t));
            }
            if let Some(k) = kind {
                obj.insert("kind".into(), json!(k));
            }
            Ok(Value::Object(obj))
        }
        "post" => {
            let mut topic = "general";
            let mut kind: Option<&str> = None;
            let mut expected_revision: Option<u64> = None;
            let mut notify_terminals: Vec<String> = Vec::new();
            let mut broadcast: Option<bool> = None;
            let mut want_json = false;
            let mut use_stdin = false;
            let mut after_double_dash = false;
            let mut pos: Vec<&str> = Vec::new();
            let mut i = 2;
            while i < args.len() {
                let raw = args[i].as_str();
                if after_double_dash {
                    pos.push(raw);
                    i += 1;
                    continue;
                }
                let (flag, inline) = split_flag(raw);
                match flag {
                    "--" if inline.is_none() => {
                        after_double_dash = true;
                        i += 1;
                    }
                    "-h" | "--help" => return Err(BOARD_USAGE.to_string()),
                    "--topic" => {
                        topic = take_non_empty_flag_value(args, &mut i, flag, inline, BOARD_USAGE)?;
                    }
                    "--kind" => {
                        kind = Some(take_non_empty_flag_value(
                            args,
                            &mut i,
                            flag,
                            inline,
                            BOARD_USAGE,
                        )?);
                    }
                    "--expected-revision" => {
                        let v = take_flag_value(args, &mut i, flag, inline)?;
                        let n = v.parse::<u64>().map_err(|_| {
                            format!("Invalid integer for --expected-revision: {v}\n{BOARD_USAGE}")
                        })?;
                        expected_revision = Some(n);
                    }
                    "--notify" => {
                        let v = take_non_empty_flag_value(args, &mut i, flag, inline, BOARD_USAGE)?;
                        notify_terminals.push(v.to_string());
                    }
                    "--broadcast" if inline.is_none() => {
                        broadcast = Some(true);
                        i += 1;
                    }
                    "--no-broadcast" if inline.is_none() => {
                        broadcast = Some(false);
                        i += 1;
                    }
                    "--json" if inline.is_none() => {
                        want_json = true;
                        i += 1;
                    }
                    "--stdin" if inline.is_none() => {
                        use_stdin = true;
                        i += 1;
                    }
                    other if other.starts_with('-') => {
                        return Err(format!(
                            "Unknown flag for 'selt board post': {other}\n{BOARD_USAGE}"
                        ));
                    }
                    _ => {
                        pos.push(raw);
                        i += 1;
                    }
                }
            }
            let message = resolve_message_arg(use_stdin, pos, BOARD_USAGE, read_stdin)?;
            let mut obj = serde_json::Map::new();
            obj.insert("type".into(), json!("plan_board_post"));
            obj.insert("topic".into(), json!(topic));
            let broadcast =
                broadcast.unwrap_or(!kind.is_some_and(|k| k.eq_ignore_ascii_case("status")));
            obj.insert("broadcast".into(), json!(broadcast));
            obj.insert("message".into(), json!(message));
            obj.insert("json".into(), json!(want_json));
            if let Some(k) = kind {
                obj.insert("kind".into(), json!(k));
            }
            if let Some(rev) = expected_revision {
                obj.insert("expectedRevision".into(), json!(rev));
            }
            if !notify_terminals.is_empty() {
                obj.insert("notifyTerminals".into(), json!(notify_terminals));
            }
            Ok(Value::Object(obj))
        }
        "delete" => {
            let mut note_id: Option<&str> = None;
            let mut topic: Option<&str> = None;
            let mut want_json = false;
            let mut i = 2;
            while i < args.len() {
                let (flag, inline) = split_flag(&args[i]);
                match flag {
                    "-h" | "--help" => return Err(BOARD_USAGE.to_string()),
                    "--id" => {
                        note_id = Some(take_non_empty_flag_value(
                            args,
                            &mut i,
                            flag,
                            inline,
                            BOARD_USAGE,
                        )?);
                    }
                    "--topic" => {
                        topic = Some(take_non_empty_flag_value(
                            args,
                            &mut i,
                            flag,
                            inline,
                            BOARD_USAGE,
                        )?);
                    }
                    "--json" if inline.is_none() => {
                        want_json = true;
                        i += 1;
                    }
                    other => {
                        return Err(format!(
                            "Unknown argument for 'selt board delete': {other}\n{BOARD_USAGE}"
                        ));
                    }
                }
            }
            if note_id.is_none() && topic.is_none() {
                return Err(format!(
                    "'selt board delete' requires --id or --topic\n{BOARD_USAGE}"
                ));
            }
            let mut obj = serde_json::Map::new();
            obj.insert("type".into(), json!("plan_board_delete"));
            obj.insert("json".into(), json!(want_json));
            if let Some(id) = note_id {
                obj.insert("noteId".into(), json!(id));
            }
            if let Some(t) = topic {
                obj.insert("topic".into(), json!(t));
            }
            Ok(Value::Object(obj))
        }
        "dispatch" => parse_board_task_dispatch(&args[2..]),
        "task" => parse_board_task_subcommand(&args[2..], read_stdin),
        other => Err(format!(
            "Unknown 'selt board' subcommand: {other}\n{BOARD_USAGE}"
        )),
    }
}

fn take_non_empty_flag_value<'a>(
    args: &'a [String],
    i: &mut usize,
    flag: &str,
    inline: Option<&'a str>,
    usage: &str,
) -> Result<&'a str, String> {
    let raw = take_flag_value(args, i, flag, inline)?;
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(format!("Flag {flag} requires a non-empty value\n{usage}"));
    }
    Ok(trimmed)
}

#[derive(Default)]
struct CliTaskSelector<'a> {
    task_id: Option<&'a str>,
    task_index: Option<u64>,
    task_text: Option<&'a str>,
}

impl<'a> CliTaskSelector<'a> {
    fn try_parse_flag(
        &mut self,
        args: &'a [String],
        i: &mut usize,
        flag: &str,
        inline: Option<&'a str>,
    ) -> Result<bool, String> {
        match flag {
            "--id" => {
                self.task_id = Some(take_non_empty_flag_value(
                    args,
                    i,
                    flag,
                    inline,
                    BOARD_USAGE,
                )?);
                Ok(true)
            }
            "--index" => {
                let v = take_flag_value(args, i, flag, inline)?;
                let n = v
                    .parse::<u64>()
                    .map_err(|_| format!("Invalid integer for --index: {v}\n{BOARD_USAGE}"))?;
                self.task_index = Some(n);
                Ok(true)
            }
            "--text" => {
                self.task_text = Some(take_non_empty_flag_value(
                    args,
                    i,
                    flag,
                    inline,
                    BOARD_USAGE,
                )?);
                Ok(true)
            }
            _ => Ok(false),
        }
    }

    fn require_any(&self, cmd_label: &str) -> Result<(), String> {
        if self.task_id.is_none() && self.task_index.is_none() && self.task_text.is_none() {
            return Err(format!(
                "'{cmd_label}' requires --id, --index, or --text\n{BOARD_USAGE}"
            ));
        }
        Ok(())
    }

    fn insert_into(&self, obj: &mut serde_json::Map<String, Value>) {
        if let Some(id) = self.task_id {
            obj.insert("taskId".into(), json!(id));
        }
        if let Some(idx) = self.task_index {
            obj.insert("taskIndex".into(), json!(idx));
        }
        if let Some(text) = self.task_text {
            obj.insert("taskText".into(), json!(text));
        }
    }
}

fn parse_board_task_dispatch(args: &[String]) -> Result<Value, String> {
    let mut target: Option<&str> = None;
    let mut selector = CliTaskSelector::default();
    let mut model: Option<&str> = None;
    let mut effort: Option<String> = None;
    let mut focus = false;
    let mut want_json = false;
    let mut i = 0;
    while i < args.len() {
        let (flag, inline) = split_flag(&args[i]);
        if selector.try_parse_flag(args, &mut i, flag, inline)? {
            continue;
        }
        match flag {
            "-h" | "--help" => return Err(BOARD_USAGE.to_string()),
            "--target" => {
                target = Some(take_non_empty_flag_value(
                    args,
                    &mut i,
                    flag,
                    inline,
                    BOARD_USAGE,
                )?);
            }
            "--model" => {
                model = Some(take_non_empty_flag_value(
                    args,
                    &mut i,
                    flag,
                    inline,
                    BOARD_USAGE,
                )?);
            }
            "--effort" => {
                let raw = take_non_empty_flag_value(args, &mut i, flag, inline, BOARD_USAGE)?;
                let norm = raw.to_ascii_lowercase();
                if !matches!(norm.as_str(), "off" | "low" | "medium" | "high" | "max") {
                    return Err(format!(
                        "Invalid effort '{raw}' (expected off, low, medium, high, or max)\n{BOARD_USAGE}"
                    ));
                }
                effort = Some(norm);
            }
            "--focus" if inline.is_none() => {
                focus = true;
                i += 1;
            }
            "--json" if inline.is_none() => {
                want_json = true;
                i += 1;
            }
            other => {
                return Err(format!(
                    "Unknown argument for 'selt board task dispatch': {other}\n{BOARD_USAGE}"
                ));
            }
        }
    }
    let mut obj = serde_json::Map::new();
    obj.insert("type".into(), json!("plan_task_dispatch"));
    obj.insert("focus".into(), json!(focus));
    obj.insert("json".into(), json!(want_json));
    if let Some(t) = target {
        obj.insert("target".into(), json!(t));
    }
    selector.insert_into(&mut obj);
    if let Some(m) = model {
        obj.insert("model".into(), json!(m));
    }
    if let Some(e) = effort {
        obj.insert("effort".into(), json!(e));
    }
    Ok(Value::Object(obj))
}

fn parse_board_task_subcommand<F: FnOnce() -> Result<String, String>>(
    args: &[String],
    read_stdin: F,
) -> Result<Value, String> {
    let Some(action) = args.first().map(String::as_str) else {
        return Err(BOARD_USAGE.to_string());
    };
    let rest = &args[1..];
    match action {
        "-h" | "--help" => Err(BOARD_USAGE.to_string()),
        "dispatch" => parse_board_task_dispatch(rest),
        "claim-next" => {
            let mut want_json = false;
            for arg in rest {
                match arg.as_str() {
                    "-h" | "--help" => return Err(BOARD_USAGE.to_string()),
                    "--json" => want_json = true,
                    other => {
                        return Err(format!(
                            "Unknown argument for 'selt board task claim-next': {other}\n{BOARD_USAGE}"
                        ));
                    }
                }
            }
            Ok(json!({ "type": "plan_task_claim_next", "json": want_json }))
        }
        "add" => {
            let mut id: Option<String> = None;
            let mut paths: Vec<String> = Vec::new();
            let mut depends_on: Vec<String> = Vec::new();
            let mut invariants: Vec<String> = Vec::new();
            let mut model: Option<String> = None;
            let mut reviewer_target: Option<String> = None;
            let mut reviewer_model: Option<String> = None;
            let mut replace = false;
            let mut want_json = false;
            let mut tasks_json: Option<String> = None;
            let mut use_stdin = false;
            let mut after_double_dash = false;
            let mut pos: Vec<&str> = Vec::new();
            let mut i = 0;
            while i < rest.len() {
                let raw = rest[i].as_str();
                if after_double_dash {
                    pos.push(raw);
                    i += 1;
                    continue;
                }
                let (flag, inline) = split_flag(raw);
                match flag {
                    "--" if inline.is_none() => {
                        after_double_dash = true;
                        i += 1;
                    }
                    "-h" | "--help" => return Err(BOARD_USAGE.to_string()),
                    "--id" => {
                        id = Some(
                            take_non_empty_flag_value(rest, &mut i, flag, inline, BOARD_USAGE)?
                                .to_string(),
                        );
                    }
                    "--path" => {
                        let v = take_non_empty_flag_value(rest, &mut i, flag, inline, BOARD_USAGE)?;
                        paths.push(v.to_string());
                    }
                    "--depends-on" => {
                        let v = take_non_empty_flag_value(rest, &mut i, flag, inline, BOARD_USAGE)?;
                        depends_on.push(v.to_string());
                    }
                    "--invariant" => {
                        let v = take_non_empty_flag_value(rest, &mut i, flag, inline, BOARD_USAGE)?;
                        invariants.push(v.to_string());
                    }
                    "--model" => {
                        model = Some(
                            take_non_empty_flag_value(rest, &mut i, flag, inline, BOARD_USAGE)?
                                .to_string(),
                        );
                    }
                    "--reviewer-target" => {
                        let v = take_non_empty_flag_value(rest, &mut i, flag, inline, BOARD_USAGE)?;
                        let norm = crate::plan_board::normalize_runtime_target(v)
                            .map_err(|e| format!("{e}\n{BOARD_USAGE}"))?;
                        reviewer_target = Some(norm);
                    }
                    "--reviewer-model" => {
                        let v = take_non_empty_flag_value(rest, &mut i, flag, inline, BOARD_USAGE)?;
                        let norm = crate::plan_board::normalize_reviewer_model(v)
                            .map_err(|e| format!("{e}\n{BOARD_USAGE}"))?;
                        reviewer_model = Some(norm);
                    }
                    "--tasks-json" => {
                        tasks_json = Some(take_flag_value(rest, &mut i, flag, inline)?.to_string());
                    }
                    "--replace" if inline.is_none() => {
                        replace = true;
                        i += 1;
                    }
                    "--json" if inline.is_none() => {
                        want_json = true;
                        i += 1;
                    }
                    "--stdin" if inline.is_none() => {
                        use_stdin = true;
                        i += 1;
                    }
                    other if other.starts_with('-') => {
                        return Err(format!(
                            "Unknown flag for 'selt board task add': {other}\n{BOARD_USAGE}"
                        ));
                    }
                    _ => {
                        pos.push(raw);
                        i += 1;
                    }
                }
            }
            let tasks_val = if let Some(raw_json) = tasks_json {
                if id.is_some()
                    || !paths.is_empty()
                    || !depends_on.is_empty()
                    || !invariants.is_empty()
                    || model.is_some()
                    || reviewer_target.is_some()
                    || reviewer_model.is_some()
                    || use_stdin
                    || !pos.is_empty()
                {
                    return Err(format!(
                        "--tasks-json cannot be combined with --id, --path, --depends-on, --invariant, --model, --reviewer-target, --reviewer-model, --stdin, or positional task text\n{BOARD_USAGE}"
                    ));
                }
                let parsed: Value = serde_json::from_str(&raw_json)
                    .map_err(|e| format!("Invalid --tasks-json: {e}\n{BOARD_USAGE}"))?;
                let Some(arr) = parsed.as_array() else {
                    return Err(format!("--tasks-json must be a JSON array\n{BOARD_USAGE}"));
                };
                if arr.is_empty() {
                    return Err(format!(
                        "--tasks-json must contain at least one task\n{BOARD_USAGE}"
                    ));
                }
                parsed
            } else {
                let text = resolve_message_arg(use_stdin, pos, BOARD_USAGE, read_stdin)?;
                let mut item = serde_json::Map::new();
                item.insert("text".into(), json!(text));
                if let Some(id) = id {
                    item.insert("id".into(), json!(id));
                }
                if !paths.is_empty() {
                    item.insert("paths".into(), json!(paths));
                }
                if !depends_on.is_empty() {
                    item.insert("dependsOn".into(), json!(depends_on));
                }
                if !invariants.is_empty() {
                    item.insert("invariants".into(), json!(invariants));
                }
                if let Some(m) = model {
                    item.insert("model".into(), json!(m));
                }
                if let Some(rt) = reviewer_target {
                    item.insert("reviewerTarget".into(), json!(rt));
                }
                if let Some(rm) = reviewer_model {
                    item.insert("reviewerModel".into(), json!(rm));
                }
                Value::Array(vec![Value::Object(item)])
            };
            Ok(json!({
                "type": "plan_task_add",
                "tasks": tasks_val,
                "replace": replace,
                "json": want_json,
            }))
        }
        "claim" => {
            let mut selector = CliTaskSelector::default();
            let mut want_json = false;
            let mut i = 0;
            while i < rest.len() {
                let (flag, inline) = split_flag(&rest[i]);
                if selector.try_parse_flag(rest, &mut i, flag, inline)? {
                    continue;
                }
                match flag {
                    "-h" | "--help" => return Err(BOARD_USAGE.to_string()),
                    "--json" if inline.is_none() => {
                        want_json = true;
                        i += 1;
                    }
                    other => {
                        return Err(format!(
                            "Unknown argument for 'selt board task claim': {other}\n{BOARD_USAGE}"
                        ));
                    }
                }
            }
            selector.require_any("selt board task claim")?;
            let mut obj = serde_json::Map::new();
            obj.insert("type".into(), json!("plan_task_claim"));
            obj.insert("json".into(), json!(want_json));
            selector.insert_into(&mut obj);
            Ok(Value::Object(obj))
        }
        "wait" => {
            let mut task_ids: Vec<String> = Vec::new();
            let mut mode: Option<&str> = None;
            let mut until: Option<&str> = None;
            let mut reason: Option<&str> = None;
            let mut want_json = false;
            let mut after_double_dash = false;
            let mut i = 0;
            while i < rest.len() {
                let raw = rest[i].as_str();
                if after_double_dash {
                    let trimmed = raw.trim();
                    if trimmed.is_empty() {
                        return Err(format!("Task ID must not be empty\n{BOARD_USAGE}"));
                    }
                    task_ids.push(trimmed.to_string());
                    i += 1;
                    continue;
                }
                let (flag, inline) = split_flag(raw);
                match flag {
                    "--" if inline.is_none() => {
                        after_double_dash = true;
                        i += 1;
                    }
                    "-h" | "--help" => return Err(BOARD_USAGE.to_string()),
                    "--task-id" | "--id" => {
                        let v = take_non_empty_flag_value(rest, &mut i, flag, inline, BOARD_USAGE)?;
                        task_ids.push(v.to_string());
                    }
                    "--mode" => {
                        let v = take_non_empty_flag_value(rest, &mut i, flag, inline, BOARD_USAGE)?;
                        if !v.eq_ignore_ascii_case("all") && !v.eq_ignore_ascii_case("any") {
                            return Err(format!(
                                "Invalid --mode '{v}' (expected all or any)\n{BOARD_USAGE}"
                            ));
                        }
                        mode = Some(v);
                    }
                    "--until" => {
                        let v = take_non_empty_flag_value(rest, &mut i, flag, inline, BOARD_USAGE)?;
                        if !v.eq_ignore_ascii_case("done") && !v.eq_ignore_ascii_case("review") {
                            return Err(format!(
                                "Invalid --until '{v}' (expected done or review)\n{BOARD_USAGE}"
                            ));
                        }
                        until = Some(v);
                    }
                    "--reason" => reason = Some(take_flag_value(rest, &mut i, flag, inline)?),
                    "--json" if inline.is_none() => {
                        want_json = true;
                        i += 1;
                    }
                    other if !other.starts_with('-') => {
                        let trimmed = other.trim();
                        if trimmed.is_empty() {
                            return Err(format!("Task ID must not be empty\n{BOARD_USAGE}"));
                        }
                        task_ids.push(trimmed.to_string());
                        i += 1;
                    }
                    other => {
                        return Err(format!(
                            "Unknown flag for 'selt board task wait': {other}\n{BOARD_USAGE}"
                        ));
                    }
                }
            }
            if task_ids.is_empty() {
                return Err(format!(
                    "'selt board task wait' requires at least one --task-id\n{BOARD_USAGE}"
                ));
            }
            let mut obj = serde_json::Map::new();
            obj.insert("type".into(), json!("plan_task_wait"));
            obj.insert("taskIds".into(), json!(task_ids));
            obj.insert("json".into(), json!(want_json));
            if let Some(m) = mode {
                obj.insert("mode".into(), json!(m.to_ascii_lowercase()));
            }
            if let Some(u) = until {
                obj.insert("until".into(), json!(u.to_ascii_lowercase()));
            }
            if let Some(r) = reason {
                obj.insert("reason".into(), json!(r));
            }
            Ok(Value::Object(obj))
        }
        "review" => {
            let mut selector = CliTaskSelector::default();
            let mut reviewer: Option<&str> = None;
            let mut want_json = false;
            let mut use_stdin = false;
            let mut after_double_dash = false;
            let mut pos: Vec<&str> = Vec::new();
            let mut i = 0;
            while i < rest.len() {
                let raw = rest[i].as_str();
                if after_double_dash {
                    pos.push(raw);
                    i += 1;
                    continue;
                }
                let (flag, inline) = split_flag(raw);
                if selector.try_parse_flag(rest, &mut i, flag, inline)? {
                    continue;
                }
                match flag {
                    "--" if inline.is_none() => {
                        after_double_dash = true;
                        i += 1;
                    }
                    "-h" | "--help" => return Err(BOARD_USAGE.to_string()),
                    "--reviewer" => {
                        reviewer = Some(take_non_empty_flag_value(
                            rest,
                            &mut i,
                            flag,
                            inline,
                            BOARD_USAGE,
                        )?);
                    }
                    "--json" if inline.is_none() => {
                        want_json = true;
                        i += 1;
                    }
                    "--stdin" if inline.is_none() => {
                        use_stdin = true;
                        i += 1;
                    }
                    other if other.starts_with('-') => {
                        return Err(format!(
                            "Unknown flag for 'selt board task review': {other}\n{BOARD_USAGE}"
                        ));
                    }
                    _ => {
                        pos.push(raw);
                        i += 1;
                    }
                }
            }
            selector.require_any("selt board task review")?;
            let summary = if use_stdin || !pos.is_empty() {
                Some(resolve_message_arg(
                    use_stdin,
                    pos,
                    BOARD_USAGE,
                    read_stdin,
                )?)
            } else {
                None
            };
            let mut obj = serde_json::Map::new();
            obj.insert("type".into(), json!("plan_task_submit_review"));
            obj.insert("json".into(), json!(want_json));
            selector.insert_into(&mut obj);
            if let Some(r) = reviewer {
                obj.insert("reviewerTerminalId".into(), json!(r));
            }
            if let Some(s) = summary {
                obj.insert("summary".into(), json!(s));
            }
            Ok(Value::Object(obj))
        }
        "complete" => {
            let mut selector = CliTaskSelector::default();
            let mut outcome: Option<&str> = None;
            let mut reason: Option<&str> = None;
            let mut message: Option<&str> = None;
            let mut notify_on_done: Option<bool> = None;
            let mut want_json = false;
            let mut i = 0;
            while i < rest.len() {
                let (flag, inline) = split_flag(&rest[i]);
                if selector.try_parse_flag(rest, &mut i, flag, inline)? {
                    continue;
                }
                match flag {
                    "-h" | "--help" => return Err(BOARD_USAGE.to_string()),
                    "--outcome" => {
                        outcome = Some(take_non_empty_flag_value(
                            rest,
                            &mut i,
                            flag,
                            inline,
                            BOARD_USAGE,
                        )?);
                    }
                    "--reason" => reason = Some(take_flag_value(rest, &mut i, flag, inline)?),
                    "--message" => message = Some(take_flag_value(rest, &mut i, flag, inline)?),
                    "--notify-on-done" if inline.is_none() => {
                        notify_on_done = Some(true);
                        i += 1;
                    }
                    "--no-notify-on-done" if inline.is_none() => {
                        notify_on_done = Some(false);
                        i += 1;
                    }
                    "--json" if inline.is_none() => {
                        want_json = true;
                        i += 1;
                    }
                    other => {
                        return Err(format!(
                            "Unknown argument for 'selt board task complete': {other}\n{BOARD_USAGE}"
                        ));
                    }
                }
            }
            selector.require_any("selt board task complete")?;
            let mut obj = serde_json::Map::new();
            obj.insert("type".into(), json!("plan_task_complete"));
            obj.insert("json".into(), json!(want_json));
            selector.insert_into(&mut obj);
            if let Some(o) = outcome {
                obj.insert("outcome".into(), json!(o));
            }
            if let Some(r) = reason {
                obj.insert("reason".into(), json!(r));
            }
            if let Some(m) = message {
                obj.insert("message".into(), json!(m));
            }
            if let Some(notify) = notify_on_done {
                obj.insert("notifyOnDone".into(), json!(notify));
            }
            Ok(Value::Object(obj))
        }
        other => Err(format!(
            "Unknown 'selt board task' subcommand: {other}\n{BOARD_USAGE}"
        )),
    }
}

fn parse_claims_subcommand(args: &[String]) -> Result<Value, String> {
    let Some(action) = args.get(1).map(String::as_str) else {
        return Err(CLAIMS_USAGE.to_string());
    };
    let rest = &args[2..];
    match action {
        "-h" | "--help" => Err(CLAIMS_USAGE.to_string()),
        "list" => {
            let mut want_json = false;
            for arg in rest {
                match arg.as_str() {
                    "-h" | "--help" => return Err(CLAIMS_USAGE.to_string()),
                    "--json" => want_json = true,
                    other => {
                        return Err(format!(
                            "Unknown argument for 'selt claims list': {other}\n{CLAIMS_USAGE}"
                        ));
                    }
                }
            }
            Ok(json!({ "type": "claims_list", "json": want_json }))
        }
        "acquire" => {
            let mut reason: Option<&str> = None;
            let mut want_json = false;
            let mut after_double_dash = false;
            let mut paths: Vec<String> = Vec::new();
            let mut i = 0;
            while i < rest.len() {
                let raw = rest[i].as_str();
                if after_double_dash {
                    paths.push(raw.to_string());
                    i += 1;
                    continue;
                }
                let (flag, inline) = split_flag(raw);
                match flag {
                    "--" if inline.is_none() => {
                        after_double_dash = true;
                        i += 1;
                    }
                    "-h" | "--help" => return Err(CLAIMS_USAGE.to_string()),
                    "--reason" => reason = Some(take_flag_value(rest, &mut i, flag, inline)?),
                    "--json" if inline.is_none() => {
                        want_json = true;
                        i += 1;
                    }
                    other if other.starts_with('-') => {
                        return Err(format!(
                            "Unknown flag for 'selt claims acquire': {other}\n{CLAIMS_USAGE}"
                        ));
                    }
                    other => {
                        paths.push(other.to_string());
                        i += 1;
                    }
                }
            }
            if paths.is_empty() {
                return Err(format!(
                    "'selt claims acquire' requires at least one path\n{CLAIMS_USAGE}"
                ));
            }
            let mut obj = serde_json::Map::new();
            obj.insert("type".into(), json!("claims_acquire"));
            obj.insert("paths".into(), json!(paths));
            obj.insert("json".into(), json!(want_json));
            if let Some(r) = reason {
                obj.insert("reason".into(), json!(r));
            }
            Ok(Value::Object(obj))
        }
        "release" => {
            let mut want_json = false;
            let mut after_double_dash = false;
            let mut paths: Vec<String> = Vec::new();
            for arg in rest {
                if after_double_dash {
                    paths.push(arg.clone());
                    continue;
                }
                match arg.as_str() {
                    "--" => after_double_dash = true,
                    "-h" | "--help" => return Err(CLAIMS_USAGE.to_string()),
                    "--json" => want_json = true,
                    other if other.starts_with('-') => {
                        return Err(format!(
                            "Unknown flag for 'selt claims release': {other}\n{CLAIMS_USAGE}"
                        ));
                    }
                    other => paths.push(other.to_string()),
                }
            }
            let mut obj = serde_json::Map::new();
            obj.insert("type".into(), json!("claims_release"));
            obj.insert("json".into(), json!(want_json));
            if !paths.is_empty() {
                obj.insert("paths".into(), json!(paths));
            }
            Ok(Value::Object(obj))
        }
        other => Err(format!(
            "Unknown 'selt claims' subcommand: {other}\n{CLAIMS_USAGE}"
        )),
    }
}

fn parse_inbox_subcommand(args: &[String]) -> Result<Value, String> {
    let mut drain = true;
    let mut want_json = false;
    for arg in args.iter().skip(1) {
        match arg.as_str() {
            "-h" | "--help" => return Err(INBOX_USAGE.to_string()),
            "--peek" => drain = false,
            "--json" => want_json = true,
            other => {
                return Err(format!(
                    "Unknown argument for 'selt inbox': {other}\n{INBOX_USAGE}"
                ));
            }
        }
    }
    Ok(json!({ "type": "inbox_read", "drain": drain, "json": want_json }))
}

fn is_gui_launch_args(args: &[String]) -> bool {
    let Some(first) = args.first().map(String::as_str) else {
        return true;
    };
    matches!(
        first,
        "--project" | "--snap" | "--scene" | "--tree" | "--size"
    ) || first.starts_with("-psn_")
}

fn parse_bool_flag(raw: &str, flag: &str, usage: &str) -> Result<bool, String> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "true" | "1" | "yes" => Ok(true),
        "false" | "0" | "no" => Ok(false),
        _ => Err(format!("Invalid boolean for {flag}: {raw}\n{usage}")),
    }
}

fn parse_handoff_subcommand<F: FnOnce() -> Result<String, String>>(
    args: &[String],
    read_stdin: F,
) -> Result<Value, String> {
    if args.len() <= 1 {
        return Err(HANDOFF_USAGE.to_string());
    }
    let mut target = "agent".to_string();
    let mut provider: Option<String> = None;
    let mut model: Option<String> = None;
    let mut effort: Option<String> = None;
    let mut title: Option<String> = None;
    let mut focus = true;
    let mut notify_parent = true;
    let mut paths: Vec<String> = Vec::new();
    let mut cwd: Option<String> = None;
    let mut want_json = false;
    let mut use_stdin = false;
    let mut after_double_dash = false;
    let mut pos: Vec<&str> = Vec::new();
    let mut i = 1;
    while i < args.len() {
        let raw = args[i].as_str();
        if after_double_dash {
            pos.push(raw);
            i += 1;
            continue;
        }
        let (flag, inline) = split_flag(raw);
        match flag {
            "--" if inline.is_none() => {
                after_double_dash = true;
                i += 1;
            }
            "-h" | "--help" => return Err(HANDOFF_USAGE.to_string()),
            "--target" => {
                let val = take_flag_value(args, &mut i, flag, inline)?
                    .trim()
                    .to_ascii_lowercase();
                target = match val.as_str() {
                    "agent" | "selt" | "core" => "agent".to_string(),
                    "claude" | "codex" | "grok" | "muse" => val,
                    "gemini" | "agy" => "gemini".to_string(),
                    other => {
                        return Err(format!(
                            "Unsupported handoff target '{other}' (expected agent, claude, codex, grok, gemini/agy, or muse)\n{HANDOFF_USAGE}"
                        ));
                    }
                };
            }
            "--provider" => {
                let val = take_flag_value(args, &mut i, flag, inline)?.trim();
                if val.is_empty() {
                    return Err(format!("--provider must not be empty\n{HANDOFF_USAGE}"));
                }
                provider = Some(val.to_string());
            }
            "--model" => {
                let val = take_flag_value(args, &mut i, flag, inline)?.trim();
                if val.is_empty() {
                    return Err(format!("--model must not be empty\n{HANDOFF_USAGE}"));
                }
                model = Some(val.to_string());
            }
            "--effort" => {
                let val = take_flag_value(args, &mut i, flag, inline)?
                    .trim()
                    .to_ascii_lowercase();
                if !matches!(val.as_str(), "off" | "low" | "medium" | "high" | "max") {
                    return Err(format!(
                        "Invalid --effort '{val}' (expected off, low, medium, high, or max)\n{HANDOFF_USAGE}"
                    ));
                }
                effort = Some(val);
            }
            "--title" => {
                let val = take_flag_value(args, &mut i, flag, inline)?.trim();
                if val.is_empty() {
                    return Err(format!("--title must not be empty\n{HANDOFF_USAGE}"));
                }
                title = Some(val.to_string());
            }
            "--no-focus" if inline.is_none() => {
                focus = false;
                i += 1;
            }
            "--focus" => {
                if let Some(val) = inline {
                    focus = parse_bool_flag(val, flag, HANDOFF_USAGE)?;
                } else {
                    focus = true;
                }
                i += 1;
            }
            "--no-notify" | "--no-notify-parent" if inline.is_none() => {
                notify_parent = false;
                i += 1;
            }
            "--notify-parent" => {
                if let Some(val) = inline {
                    notify_parent = parse_bool_flag(val, flag, HANDOFF_USAGE)?;
                } else {
                    notify_parent = true;
                }
                i += 1;
            }
            "--path" => {
                let val = take_flag_value(args, &mut i, flag, inline)?.trim();
                if val.is_empty() {
                    return Err(format!("--path must not be empty\n{HANDOFF_USAGE}"));
                }
                if paths.len() >= 8 {
                    return Err(format!("Too many --path entries (max 8)\n{HANDOFF_USAGE}"));
                }
                paths.push(val.to_string());
            }
            "--cwd" => {
                let val = take_flag_value(args, &mut i, flag, inline)?.trim();
                if val.is_empty() {
                    return Err(format!("--cwd must not be empty\n{HANDOFF_USAGE}"));
                }
                let p = PathBuf::from(val);
                let abs = if p.is_absolute() {
                    p
                } else {
                    std::env::current_dir()
                        .map(|d| d.join(p))
                        .unwrap_or_else(|_| PathBuf::from(val))
                };
                cwd = Some(abs.to_string_lossy().to_string());
            }
            "--json" if inline.is_none() => {
                want_json = true;
                i += 1;
            }
            "--stdin" if inline.is_none() => {
                use_stdin = true;
                i += 1;
            }
            other if other.starts_with('-') => {
                return Err(format!(
                    "Unknown flag for 'selt handoff': {other}\n{HANDOFF_USAGE}"
                ));
            }
            _ => {
                pos.push(raw);
                i += 1;
            }
        }
    }
    let prompt = resolve_message_arg(use_stdin, pos, HANDOFF_USAGE, read_stdin)?;
    if prompt.contains('\0') {
        return Err("handoff prompt must not contain NUL bytes".to_string());
    }
    let resolved_cwd = cwd.or_else(|| {
        std::env::current_dir()
            .ok()
            .map(|d| d.to_string_lossy().to_string())
    });

    let mut obj = serde_json::Map::new();
    obj.insert("type".into(), json!("handoff"));
    obj.insert("target".into(), json!(target));
    obj.insert("prompt".into(), json!(prompt));
    obj.insert("focus".into(), json!(focus));
    obj.insert("notifyParent".into(), json!(notify_parent));
    obj.insert("json".into(), json!(want_json));
    if let Some(dir) = resolved_cwd {
        obj.insert("cwd".into(), json!(dir));
    }
    if let Some(p) = provider {
        obj.insert("provider".into(), json!(p));
    }
    if let Some(m) = model {
        obj.insert("model".into(), json!(m));
    }
    if let Some(e) = effort {
        obj.insert("effort".into(), json!(e));
    }
    if let Some(t) = title {
        obj.insert("title".into(), json!(t));
    }
    if !paths.is_empty() {
        obj.insert("paths".into(), json!(paths));
    }
    Ok(Value::Object(obj))
}

fn parse_sessions_subcommand<F: FnOnce() -> Result<String, String>>(
    args: &[String],
    read_stdin: F,
) -> Result<Value, String> {
    let Some(action) = args.get(1).map(String::as_str) else {
        return Err(SESSIONS_USAGE.to_string());
    };
    match action {
        "-h" | "--help" => Err(SESSIONS_USAGE.to_string()),
        "list" => {
            let mut want_json = false;
            let mut i = 2;
            while i < args.len() {
                match args[i].as_str() {
                    "-h" | "--help" => return Err(SESSIONS_USAGE.to_string()),
                    "--json" => {
                        want_json = true;
                        i += 1;
                    }
                    other => {
                        return Err(format!(
                            "Unknown argument for 'selt sessions list': {other}\n{SESSIONS_USAGE}"
                        ));
                    }
                }
            }
            Ok(json!({ "type": "session_list_live", "json": want_json }))
        }
        "read" => {
            let mut terminal: Option<&str> = None;
            let mut session: Option<&str> = None;
            let mut limit: Option<usize> = None;
            let mut offset: Option<usize> = None;
            let mut include_tool_results = false;
            let mut want_json = false;
            let mut i = 2;
            while i < args.len() {
                let raw = args[i].as_str();
                let (flag, inline) = split_flag(raw);
                match flag {
                    "-h" | "--help" => return Err(SESSIONS_USAGE.to_string()),
                    "--terminal" => {
                        terminal = Some(take_flag_value(args, &mut i, flag, inline)?);
                    }
                    "--session" => {
                        session = Some(take_flag_value(args, &mut i, flag, inline)?);
                    }
                    "--limit" => {
                        let val = take_flag_value(args, &mut i, flag, inline)?;
                        let parsed = val.parse::<usize>().ok().filter(|&n| n >= 1).ok_or_else(
                            || {
                                format!(
                                    "Invalid positive integer for --limit: {val}\n{SESSIONS_USAGE}"
                                )
                            },
                        )?;
                        limit = Some(parsed);
                    }
                    "--offset" => {
                        let val = take_flag_value(args, &mut i, flag, inline)?;
                        let parsed = val.parse::<usize>().map_err(|_| {
                            format!("Invalid integer for --offset: {val}\n{SESSIONS_USAGE}")
                        })?;
                        offset = Some(parsed);
                    }
                    "--include-tool-results" if inline.is_none() => {
                        include_tool_results = true;
                        i += 1;
                    }
                    "--json" if inline.is_none() => {
                        want_json = true;
                        i += 1;
                    }
                    other if other.starts_with('-') => {
                        return Err(format!(
                            "Unknown flag for 'selt sessions read': {other}\n{SESSIONS_USAGE}"
                        ));
                    }
                    _ => {
                        if session.is_some() || terminal.is_some() {
                            return Err(format!(
                                "Unexpected positional argument for 'selt sessions read': {raw}\n{SESSIONS_USAGE}"
                            ));
                        }
                        session = Some(raw);
                        i += 1;
                    }
                }
            }
            match (
                terminal.map(str::trim).filter(|s| !s.is_empty()),
                session.map(str::trim).filter(|s| !s.is_empty()),
            ) {
                (Some(_), Some(_)) => Err(format!(
                    "Specify either --terminal or --session, not both\n{SESSIONS_USAGE}"
                )),
                (None, None) => Err(format!(
                    "Missing target (<session-id>, --session <id>, or --terminal <id>)\n{SESSIONS_USAGE}"
                )),
                (tid, sid) => {
                    let mut obj = serde_json::Map::new();
                    obj.insert("type".into(), json!("session_read"));
                    if let Some(t) = tid {
                        obj.insert("targetTerminalId".into(), json!(t));
                    }
                    if let Some(s) = sid {
                        obj.insert("targetSessionId".into(), json!(s));
                    }
                    if let Some(l) = limit {
                        obj.insert("limit".into(), json!(l));
                    }
                    if let Some(o) = offset {
                        obj.insert("offset".into(), json!(o));
                    }
                    if include_tool_results {
                        obj.insert("includeToolResults".into(), json!(true));
                    }
                    if want_json {
                        obj.insert("json".into(), json!(true));
                    }
                    Ok(Value::Object(obj))
                }
            }
        }
        "search" => {
            let mut limit: Option<usize> = None;
            let mut want_json = false;
            let mut after_double_dash = false;
            let mut pos: Vec<&str> = Vec::new();
            let mut i = 2;
            while i < args.len() {
                let raw = args[i].as_str();
                if after_double_dash {
                    pos.push(raw);
                    i += 1;
                    continue;
                }
                let (flag, inline) = split_flag(raw);
                match flag {
                    "--" if inline.is_none() => {
                        after_double_dash = true;
                        i += 1;
                    }
                    "-h" | "--help" => return Err(SESSIONS_USAGE.to_string()),
                    "--limit" => {
                        let val = take_flag_value(args, &mut i, flag, inline)?;
                        let parsed = val.parse::<usize>().ok().filter(|&n| n >= 1).ok_or_else(
                            || {
                                format!(
                                    "Invalid positive integer for --limit: {val}\n{SESSIONS_USAGE}"
                                )
                            },
                        )?;
                        limit = Some(parsed);
                    }
                    "--json" if inline.is_none() => {
                        want_json = true;
                        i += 1;
                    }
                    other if other.starts_with('-') => {
                        return Err(format!(
                            "Unknown flag for 'selt sessions search': {other}\n{SESSIONS_USAGE}"
                        ));
                    }
                    _ => {
                        pos.push(raw);
                        i += 1;
                    }
                }
            }
            let query = pos.join(" ").trim().to_string();
            if query.is_empty() {
                return Err(format!("Missing search query\n{SESSIONS_USAGE}"));
            }
            let mut obj = serde_json::Map::new();
            obj.insert("type".into(), json!("session_search"));
            obj.insert("query".into(), json!(query));
            if let Some(l) = limit {
                obj.insert("limit".into(), json!(l));
            }
            if want_json {
                obj.insert("json".into(), json!(true));
            }
            Ok(Value::Object(obj))
        }
        "send" => {
            let mut terminal: Option<&str> = None;
            let mut session: Option<&str> = None;
            let mut notify_on_done = false;
            let mut use_stdin = false;
            let mut after_double_dash = false;
            let mut pos: Vec<&str> = Vec::new();
            let mut i = 2;
            while i < args.len() {
                let raw = args[i].as_str();
                if after_double_dash {
                    pos.push(raw);
                    i += 1;
                    continue;
                }
                let (flag, inline) = split_flag(raw);
                match flag {
                    "--" if inline.is_none() => {
                        after_double_dash = true;
                        i += 1;
                    }
                    "-h" | "--help" => return Err(SESSIONS_USAGE.to_string()),
                    "--terminal" => {
                        terminal = Some(take_flag_value(args, &mut i, flag, inline)?);
                    }
                    "--session" => {
                        session = Some(take_flag_value(args, &mut i, flag, inline)?);
                    }
                    "--notify-on-done" if inline.is_none() => {
                        notify_on_done = true;
                        i += 1;
                    }
                    "--stdin" if inline.is_none() => {
                        use_stdin = true;
                        i += 1;
                    }
                    other if other.starts_with('-') => {
                        return Err(format!(
                            "Unknown flag for 'selt sessions send': {other}\n{SESSIONS_USAGE}"
                        ));
                    }
                    _ => {
                        pos.push(raw);
                        i += 1;
                    }
                }
            }
            match (
                terminal.filter(|s| !s.trim().is_empty()),
                session.filter(|s| !s.trim().is_empty()),
            ) {
                (Some(_), Some(_)) => Err(format!(
                    "Specify either --terminal or --session, not both\n{SESSIONS_USAGE}"
                )),
                (None, None) => Err(format!(
                    "Missing target (--terminal <id> or --session <id>)\n{SESSIONS_USAGE}"
                )),
                (Some(tid), None) => {
                    let message = resolve_message_arg(use_stdin, pos, SESSIONS_USAGE, read_stdin)?;
                    let mut obj = serde_json::Map::new();
                    obj.insert("type".into(), json!("session_send"));
                    obj.insert("targetTerminalId".into(), json!(tid.trim()));
                    obj.insert("message".into(), json!(message));
                    if notify_on_done {
                        obj.insert("notifyOnDone".into(), json!(true));
                    }
                    Ok(Value::Object(obj))
                }
                (None, Some(sid)) => {
                    let message = resolve_message_arg(use_stdin, pos, SESSIONS_USAGE, read_stdin)?;
                    let mut obj = serde_json::Map::new();
                    obj.insert("type".into(), json!("session_send"));
                    obj.insert("targetSessionId".into(), json!(sid.trim()));
                    obj.insert("message".into(), json!(message));
                    if notify_on_done {
                        obj.insert("notifyOnDone".into(), json!(true));
                    }
                    Ok(Value::Object(obj))
                }
            }
        }
        "spawn" | "handoff" | "new" => parse_handoff_subcommand(&args[1..], read_stdin),
        "close" => {
            let mut terminal: Option<&str> = None;
            let mut session: Option<&str> = None;
            let mut force = false;
            let mut i = 2;
            while i < args.len() {
                let (flag, inline) = split_flag(&args[i]);
                match flag {
                    "-h" | "--help" => return Err(SESSIONS_USAGE.to_string()),
                    "--terminal" => {
                        terminal = Some(take_flag_value(args, &mut i, flag, inline)?);
                    }
                    "--session" => {
                        session = Some(take_flag_value(args, &mut i, flag, inline)?);
                    }
                    "--force" if inline.is_none() => {
                        force = true;
                        i += 1;
                    }
                    other => {
                        return Err(format!(
                            "Unknown argument for 'selt sessions close': {other}\n{SESSIONS_USAGE}"
                        ));
                    }
                }
            }
            let terminal = terminal.map(str::trim).filter(|s| !s.is_empty());
            let session = session.map(str::trim).filter(|s| !s.is_empty());
            if terminal.is_none() && session.is_none() {
                return Err(format!(
                    "Missing target (--terminal <id> or --session <id>)\n{SESSIONS_USAGE}"
                ));
            }
            let mut obj = serde_json::Map::new();
            obj.insert("type".into(), json!("session_close"));
            obj.insert("force".into(), json!(force));
            if let Some(tid) = terminal {
                obj.insert("targetTerminalId".into(), json!(tid));
            }
            if let Some(sid) = session {
                obj.insert("targetSessionId".into(), json!(sid));
            }
            Ok(Value::Object(obj))
        }
        other => Err(format!(
            "Unknown 'selt sessions' subcommand: {other}\n{SESSIONS_USAGE}"
        )),
    }
}

pub fn parse_cli_subcommand_with_stdin<F: FnOnce() -> Result<String, String>>(
    args: &[String],
    read_stdin: F,
) -> Option<Result<Value, String>> {
    let sub = args.first()?.as_str();
    match sub {
        "board" => Some(parse_board_subcommand(args, read_stdin)),
        "claims" => Some(parse_claims_subcommand(args)),
        "inbox" => Some(parse_inbox_subcommand(args)),
        "sessions" => Some(parse_sessions_subcommand(args, read_stdin)),
        "handoff" => Some(parse_handoff_subcommand(args, read_stdin)),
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
            if matches!(
                args.get(1).map(String::as_str),
                Some("-h" | "--help" | "help")
            ) {
                return Some(Err(PREVIEW_USAGE.to_string()));
            }
            let mut cmd = serde_json::Map::new();
            cmd.insert("type".into(), json!("preview"));
            // Shorthand `selt preview http://localhost:3000 [--new-tab] ...`
            // Default action to `status` when omitted or when `args[1]` starts with `-`.
            let (action, mut i) = match args.get(1).map(String::as_str) {
                None => ("status", 2),
                Some(first) if first.starts_with('-') => ("status", 1),
                Some(first) if first.starts_with("http://") || first.starts_with("https://") => {
                    cmd.insert("url".into(), json!(first));
                    ("open", 2)
                }
                Some(first) => (first, 2),
            };
            cmd.insert("action".into(), json!(action));
            let mut pos: Vec<&str> = Vec::new();
            let mut use_stdin = false;
            let mut after_double_dash = false;
            while i < args.len() {
                let arg = args[i].as_str();
                if after_double_dash {
                    pos.push(arg);
                    i += 1;
                    continue;
                }
                match arg {
                    "--" => {
                        after_double_dash = true;
                        i += 1;
                    }
                    "-h" | "--help" => return Some(Err(PREVIEW_USAGE.to_string())),
                    "--preview-id" | "--expected-origin" | "--selector" | "--text" | "--format"
                    | "--state" | "--url-contains" | "--value" | "--label" | "--button"
                    | "--observe" => {
                        let Some(val) = args.get(i + 1) else {
                            return Some(Err(format!("Missing value for {arg}")));
                        };
                        let key = match arg {
                            "--preview-id" => "previewId",
                            "--expected-origin" => "expectedOrigin",
                            "--selector" => "selector",
                            "--text" => "text",
                            "--format" => "format",
                            "--state" => "state",
                            "--url-contains" => "urlContains",
                            "--value" => "value",
                            "--label" => "label",
                            "--button" => "button",
                            "--observe" => "observe",
                            _ => unreachable!(),
                        };
                        cmd.insert(key.into(), json!(val));
                        i += 2;
                    }
                    "--x" | "--y" | "--from-x" | "--from-y" | "--to-x" | "--to-y" => {
                        let Some(val) = args.get(i + 1) else {
                            return Some(Err(format!("Missing value for {arg}")));
                        };
                        let Ok(n) = val.parse::<i32>() else {
                            return Some(Err(format!("Invalid integer for {arg}: {val}")));
                        };
                        let key = match arg {
                            "--x" => "x",
                            "--y" => "y",
                            "--from-x" => "fromX",
                            "--from-y" => "fromY",
                            "--to-x" => "toX",
                            "--to-y" => "toY",
                            _ => unreachable!(),
                        };
                        cmd.insert(key.into(), json!(n));
                        i += 2;
                    }
                    "--clicks" | "--steps" => {
                        let Some(val) = args.get(i + 1) else {
                            return Some(Err(format!("Missing value for {arg}")));
                        };
                        let Ok(n) = val.parse::<u32>() else {
                            return Some(Err(format!("Invalid integer for {arg}: {val}")));
                        };
                        let key = if arg == "--clicks" { "clicks" } else { "steps" };
                        cmd.insert(key.into(), json!(n));
                        i += 2;
                    }
                    "--rect" => {
                        let Some(val) = args.get(i + 1) else {
                            return Some(Err("Missing value for --rect (x,y,width,height)".into()));
                        };
                        let parts: Vec<&str> = val.split(',').map(str::trim).collect();
                        if parts.len() != 4 {
                            return Some(Err(format!(
                                "Invalid --rect (expected x,y,width,height): {val}"
                            )));
                        }
                        let (Ok(x), Ok(y), Ok(w), Ok(h)) = (
                            parts[0].parse::<i32>(),
                            parts[1].parse::<i32>(),
                            parts[2].parse::<u32>(),
                            parts[3].parse::<u32>(),
                        ) else {
                            return Some(Err(format!(
                                "Invalid --rect numbers (expected x,y,width,height): {val}"
                            )));
                        };
                        if w == 0 || h == 0 {
                            return Some(Err("--rect width and height must be positive".into()));
                        }
                        cmd.insert(
                            "rect".into(),
                            json!({ "x": x, "y": y, "width": w, "height": h }),
                        );
                        i += 2;
                    }
                    "--steps-json" => {
                        let Some(val) = args.get(i + 1) else {
                            return Some(Err("Missing value for --steps-json".into()));
                        };
                        let parsed = match serde_json::from_str::<Value>(val) {
                            Ok(v) if v.is_array() => v,
                            Ok(_) => {
                                return Some(Err("--steps-json must be a JSON array".into()));
                            }
                            Err(err) => {
                                return Some(Err(format!("Invalid --steps-json: {err}")));
                            }
                        };
                        cmd.insert("steps".into(), parsed);
                        i += 2;
                    }
                    "--stdin" => {
                        use_stdin = true;
                        i += 1;
                    }
                    "--abort-on-no-effect" => {
                        cmd.insert("abortOnNoEffect".into(), json!(true));
                        i += 1;
                    }
                    "--no-stop-on-navigation" => {
                        cmd.insert("stopOnNavigation".into(), json!(false));
                        i += 1;
                    }
                    "--no-stop-on-dialog" => {
                        cmd.insert("stopOnDialog".into(), json!(false));
                        i += 1;
                    }
                    "--no-stop-on-popup" => {
                        cmd.insert("stopOnPopup".into(), json!(false));
                        i += 1;
                    }
                    "--timeout-ms" => {
                        let Some(val) = args.get(i + 1) else {
                            return Some(Err("Missing value for --timeout-ms".into()));
                        };
                        let Ok(ms) = val.parse::<u64>() else {
                            return Some(Err(format!("Invalid value for --timeout-ms: {val}")));
                        };
                        cmd.insert("timeoutMs".into(), json!(ms));
                        i += 2;
                    }
                    "--full-scale" => {
                        cmd.insert("fullScale".into(), json!(true));
                        i += 1;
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
                    "--delta" => {
                        cmd.insert("deltaSinceLast".into(), json!(true));
                        i += 1;
                    }
                    "--json" => {
                        cmd.insert("json".into(), json!(true));
                        i += 1;
                    }
                    other if other.starts_with('-') && other.parse::<i32>().is_err() => {
                        return Some(Err(format!("Unknown preview flag: {other}")));
                    }
                    other => {
                        pos.push(other);
                        i += 1;
                    }
                }
            }
            match action {
                "open" => {
                    if !cmd.contains_key("url") {
                        let Some(url) = pos.first() else {
                            return Some(Err("Usage: selt preview open <url>".into()));
                        };
                        cmd.insert("url".into(), json!(url));
                    }
                }
                "viewport" => {
                    if !cmd.contains_key("viewport") {
                        let Some(vp) = pos.first() else {
                            return Some(Err(
                                "Usage: selt preview viewport <desktop|tablet|mobile>".into(),
                            ));
                        };
                        cmd.insert("viewport".into(), json!(vp));
                    }
                }
                "click" => {
                    let has_xy = cmd.contains_key("x") && cmd.contains_key("y");
                    if !cmd.contains_key("selector") && !has_xy {
                        let Some(sel) = pos.first() else {
                            return Some(Err(
                                "Usage: selt preview click <selector> | --x <px> --y <px>".into(),
                            ));
                        };
                        cmd.insert("selector".into(), json!(sel));
                    }
                }
                "hover" => {
                    let has_xy = cmd.contains_key("x") && cmd.contains_key("y");
                    if !cmd.contains_key("selector") && !has_xy {
                        let Some(sel) = pos.first() else {
                            return Some(Err(
                                "Usage: selt preview hover <selector> | --x <px> --y <px>".into(),
                            ));
                        };
                        cmd.insert("selector".into(), json!(sel));
                    }
                }
                "drag" => {
                    if !(cmd.contains_key("fromX")
                        && cmd.contains_key("fromY")
                        && cmd.contains_key("toX")
                        && cmd.contains_key("toY"))
                    {
                        return Some(Err(
                            "Usage: selt preview drag --from-x <px> --from-y <px> --to-x <px> --to-y <px> [--steps <n>]"
                                .into(),
                        ));
                    }
                }
                "batch" => {
                    if !cmd.contains_key("steps") {
                        let raw = if use_stdin {
                            match read_stdin() {
                                Ok(s) => s,
                                Err(err) => return Some(Err(err)),
                            }
                        } else if let Some(first) = pos.first() {
                            (*first).to_string()
                        } else {
                            return Some(Err(
                                "Usage: selt preview batch --steps-json '[...]' | --stdin [--observe delta|snapshot|screenshot|foveated|snapshot_and_screenshot|none]"
                                    .into(),
                            ));
                        };
                        let parsed = match serde_json::from_str::<Value>(&raw) {
                            Ok(v) if v.is_array() => v,
                            Ok(_) => {
                                return Some(Err("batch steps must be a JSON array".into()));
                            }
                            Err(err) => {
                                return Some(Err(format!("Invalid batch steps JSON: {err}")));
                            }
                        };
                        cmd.insert("steps".into(), parsed);
                    }
                }
                "fill" | "type" => {
                    let mut pi = 0;
                    if !cmd.contains_key("selector") {
                        let Some(sel) = pos.get(pi) else {
                            return Some(Err(format!(
                                "Usage: selt preview {action} <selector> <text>"
                            )));
                        };
                        cmd.insert("selector".into(), json!(sel));
                        pi += 1;
                    }
                    if !cmd.contains_key("text") {
                        let Some(txt) = pos.get(pi) else {
                            return Some(Err(format!(
                                "Usage: selt preview {action} <selector> <text>"
                            )));
                        };
                        cmd.insert("text".into(), json!(txt));
                    }
                }
                "press" => {
                    if !cmd.contains_key("key") {
                        let Some(key) = pos.first() else {
                            return Some(Err("Usage: selt preview press <key>".into()));
                        };
                        cmd.insert("key".into(), json!(key));
                    }
                    if !cmd.contains_key("selector")
                        && let Some(sel) = pos.get(1)
                    {
                        cmd.insert("selector".into(), json!(sel));
                    }
                }
                "get" => {
                    if !cmd.contains_key("property") {
                        let Some(prop) = pos.first() else {
                            return Some(Err(
                                "Usage: selt preview get <text|html|value|title|url> [selector]"
                                    .into(),
                            ));
                        };
                        cmd.insert("property".into(), json!(prop));
                    }
                    if !cmd.contains_key("selector")
                        && let Some(sel) = pos.get(1)
                    {
                        cmd.insert("selector".into(), json!(sel));
                    }
                }
                "wait" => {
                    if let Some(arg) = pos.first() {
                        if let Ok(ms) = arg.parse::<u64>() {
                            if !cmd.contains_key("ms") {
                                cmd.insert("ms".into(), json!(ms));
                            }
                        } else if !cmd.contains_key("selector") {
                            cmd.insert("selector".into(), json!(arg));
                        }
                    }
                }
                "scroll" => {
                    if !cmd.contains_key("direction")
                        && let Some(dir) = pos.first()
                    {
                        cmd.insert("direction".into(), json!(dir));
                    }
                    if !cmd.contains_key("amount")
                        && let Some(amt) = pos.get(1).and_then(|s| s.parse::<i32>().ok())
                    {
                        cmd.insert("amount".into(), json!(amt));
                    }
                }
                "logs" => {
                    if !cmd.contains_key("kind")
                        && let Some(kind) = pos.first()
                    {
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
        _ if is_gui_launch_args(args) => None,
        other => Some(Err(format!("Unknown selt command: {other}\n\n{CLI_USAGE}"))),
    }
}

pub fn parse_cli_subcommand(args: &[String]) -> Option<Result<Value, String>> {
    parse_cli_subcommand_with_stdin(args, || {
        let mut buf = Vec::new();
        std::io::stdin()
            .take((MAX_CLI_STDIN_BYTES + 1) as u64)
            .read_to_end(&mut buf)
            .map_err(|e| format!("Failed to read stdin: {e}"))?;
        if buf.len() > MAX_CLI_STDIN_BYTES {
            return Err(format!("stdin exceeds {MAX_CLI_STDIN_BYTES} bytes"));
        }
        String::from_utf8(buf).map_err(|e| format!("stdin is not valid UTF-8: {e}"))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cli_server_authenticates_dispatches_and_parses_subcommands() {
        let dir = std::env::temp_dir().join(format!("selt-cli-srv-{}", Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        let sock_req = PathBuf::from(format!("/tmp/selt-cli-ut-{}.sock", std::process::id()));
        let srv = CliControlServer::bind(sock_req, Some(&dir), None).unwrap();
        let sock = srv.socket_path().to_path_buf();
        #[cfg(unix)]
        {
            let parent_mode = fs::metadata(sock.parent().unwrap())
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(parent_mode, 0o700, "fallback socket dir must be 0o700");
        }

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
        let srv2 = CliControlServer::bind(sock2, Some(&dir), None).unwrap();
        let sock2 = srv2.socket_path().to_path_buf();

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

    #[test]
    fn preview_cli_parses_wait_text_and_url_shorthand_trailing_flags() {
        let wait_cmd = parse_cli_subcommand(&[
            "preview".into(),
            "wait".into(),
            "--text".into(),
            "Dashboard".into(),
            "--preview-id".into(),
            "preview-1".into(),
        ])
        .unwrap()
        .unwrap();
        assert_eq!(wait_cmd["action"], "wait");
        assert_eq!(wait_cmd["text"], "Dashboard");
        assert_eq!(wait_cmd["previewId"], "preview-1");

        let open_cmd = parse_cli_subcommand(&[
            "preview".into(),
            "http://localhost:3000".into(),
            "--new-tab".into(),
            "--clear-errors".into(),
        ])
        .unwrap()
        .unwrap();
        assert_eq!(open_cmd["action"], "open");
        assert_eq!(open_cmd["url"], "http://localhost:3000");
        assert_eq!(open_cmd["newTab"], true);
        assert_eq!(open_cmd["clearErrors"], true);
    }

    #[test]
    fn preview_cli_parser_hardening_and_new_flags() {
        // Default action to "status" when args[1] starts with '-'.
        let st = parse_cli_subcommand(&["preview".into(), "--preview-id".into(), "p-1".into()])
            .unwrap()
            .unwrap();
        assert_eq!(st["action"], "status");
        assert_eq!(st["previewId"], "p-1");

        // New flags: --format, --full-scale, --timeout-ms, --state, --url-contains, --value, --label.
        let shot = parse_cli_subcommand(&[
            "preview".into(),
            "screenshot".into(),
            "--format".into(),
            "png".into(),
            "--full-scale".into(),
        ])
        .unwrap()
        .unwrap();
        assert_eq!(shot["format"], "png");
        assert_eq!(shot["fullScale"], true);

        let wait = parse_cli_subcommand(&[
            "preview".into(),
            "wait".into(),
            "--timeout-ms".into(),
            "5000".into(),
            "--state".into(),
            "visible".into(),
            "--url-contains".into(),
            "/dash".into(),
        ])
        .unwrap()
        .unwrap();
        assert_eq!(wait["timeoutMs"], 5000);
        assert_eq!(wait["state"], "visible");
        assert_eq!(wait["urlContains"], "/dash");

        let sel = parse_cli_subcommand(&[
            "preview".into(),
            "select_option".into(),
            "#country".into(),
            "--value".into(),
            "US".into(),
            "--label".into(),
            "United States".into(),
        ])
        .unwrap()
        .unwrap();
        assert_eq!(sel["selector"], "#country");
        assert_eq!(sel["value"], "US");
        assert_eq!(sel["label"], "United States");

        // Does not overwrite flag-provided selector with positional arg.
        let fill = parse_cli_subcommand(&[
            "preview".into(),
            "fill".into(),
            "--selector".into(),
            "#email".into(),
            "user@example.com".into(),
        ])
        .unwrap()
        .unwrap();
        assert_eq!(fill["selector"], "#email");
        assert_eq!(fill["text"], "user@example.com");

        // Negative scroll amount stays positional.
        let scroll = parse_cli_subcommand(&[
            "preview".into(),
            "scroll".into(),
            "down".into(),
            "-120".into(),
        ])
        .unwrap()
        .unwrap();
        assert_eq!(scroll["direction"], "down");
        assert_eq!(scroll["amount"], -120);

        // Help and `--expected-origin` support.
        let help = parse_cli_subcommand(&["preview".into(), "--help".into()])
            .unwrap()
            .unwrap_err();
        assert!(help.contains("selt preview [open] <url>"));
        let sub_help = parse_cli_subcommand(&["preview".into(), "screenshot".into(), "-h".into()])
            .unwrap()
            .unwrap_err();
        assert!(sub_help.contains("selt preview screenshot"));
        let exp = parse_cli_subcommand(&[
            "preview".into(),
            "status".into(),
            "--expected-origin".into(),
            "http://localhost:3000".into(),
        ])
        .unwrap()
        .unwrap();
        assert_eq!(exp["expectedOrigin"], "http://localhost:3000");

        // Dangling and unknown flags are rejected cleanly.
        assert!(
            parse_cli_subcommand(&["preview".into(), "status".into(), "--preview-id".into()])
                .unwrap()
                .is_err()
        );
        assert!(
            parse_cli_subcommand(&["preview".into(), "status".into(), "--bogus".into()])
                .unwrap()
                .is_err()
        );
        assert!(
            parse_cli_subcommand(&[
                "preview".into(),
                "wait".into(),
                "--timeout-ms".into(),
                "nope".into(),
            ])
            .unwrap()
            .is_err()
        );
    }

    #[cfg(unix)]
    #[test]
    fn handoff_mints_unique_request_id_and_emits_matching_cancel_on_disconnect() {
        let dir = std::env::temp_dir().join(format!("selt-cli-ho-{}", Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        let sock_req = PathBuf::from(format!("/tmp/selt-cli-ho-{}.sock", std::process::id()));
        let srv = CliControlServer::bind(sock_req, Some(&dir), None).unwrap();
        let sock = srv.socket_path().to_path_buf();

        let mut stream = UnixStream::connect(&sock).unwrap();
        let payload = json!({
            "token": srv.token(),
            "command": {
                "type": "preview",
                "action": "handoff",
                "previewId": "preview-9",
                "reason": "solve login"
            }
        });
        stream
            .write_all(format!("{payload}\n").as_bytes())
            .and_then(|_| stream.flush())
            .unwrap();

        let mut handoff_cmd = None;
        for _ in 0..80 {
            if let Some(cmd) = srv.drain().into_iter().next() {
                handoff_cmd = Some(cmd);
                break;
            }
            thread::sleep(Duration::from_millis(15));
        }
        let handoff_cmd = handoff_cmd.expect("handoff command should arrive");
        let req_id = handoff_cmd.command["handoffRequestId"]
            .as_u64()
            .expect("handoffRequestId must be injected");
        assert!(req_id >= 1);

        // Disconnect client without replying -> server emits cancel_handoff with matching ID.
        drop(stream);
        let mut cancel_cmd = None;
        for _ in 0..80 {
            if let Some(cmd) = srv.drain().into_iter().next() {
                cancel_cmd = Some(cmd);
                break;
            }
            thread::sleep(Duration::from_millis(20));
        }
        let cancel_cmd = cancel_cmd.expect("cancel_handoff should be emitted on disconnect");
        assert_eq!(cancel_cmd.command["type"], "cancel_handoff");
        assert_eq!(cancel_cmd.command["cmd"], "cancel_handoff");
        assert_eq!(cancel_cmd.command["handoffRequestId"], req_id);
        assert_eq!(cancel_cmd.command["previewId"], "preview-9");

        drop(srv);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn discover_cli_control_rejects_stale_env_socket_and_falls_back() {
        let dir = std::env::temp_dir().join(format!("selt-cli-disc-{}", Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        let live_sock = dir.join("live.sock");
        fs::write(&live_sock, "").unwrap();
        let stale_sock = dir.join("missing.sock");
        let disc = CliDiscoveryFile {
            socket_path: live_sock.to_string_lossy().into_owned(),
            token: "file-tok".to_string(),
            pid: std::process::id(),
        };
        fs::write(
            cli_discovery_path(&dir),
            serde_json::to_string(&disc).unwrap(),
        )
        .unwrap();

        let found = discover_cli_control_with_env(Some(&dir), stale_sock.to_str(), Some("env-tok"))
            .expect("should fall back to discovery file");
        assert_eq!(found, (live_sock.clone(), "file-tok".to_string()));

        assert!(
            discover_cli_control_with_env(None, stale_sock.to_str(), Some("env-tok")).is_none()
        );

        let found_env =
            discover_cli_control_with_env(Some(&dir), live_sock.to_str(), Some("env-tok"))
                .expect("existing env socket should win");
        assert_eq!(found_env, (live_sock, "env-tok".to_string()));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn parses_board_and_sessions_subcommands_and_edge_cases() {
        let s = |vals: &[&str]| vals.iter().map(|v| (*v).to_string()).collect::<Vec<_>>();

        // Bare, help, and unknown sub-actions must return Some(Err(_)), never None.
        for bad in [
            &["board"][..],
            &["board", "--help"][..],
            &["board", "-h"][..],
            &["board", "bogus"][..],
            &["sessions"][..],
            &["sessions", "--help"][..],
            &["sessions", "-h"][..],
            &["sessions", "bogus"][..],
        ] {
            let res = parse_cli_subcommand(&s(bad));
            assert!(
                matches!(res, Some(Err(_))),
                "expected Some(Err(_)) for {bad:?}, got {res:?}"
            );
        }

        // board read
        let br = parse_cli_subcommand(&s(&[
            "board",
            "read",
            "--json",
            "--topic=contract:api",
            "--kind",
            "contract",
        ]))
        .unwrap()
        .unwrap();
        assert_eq!(br["type"], "plan_board_read");
        assert_eq!(br["json"], true);
        assert_eq!(br["topic"], "contract:api");
        assert_eq!(br["kind"], "contract");

        // board post: multi-word, --, --topic=, --no-broadcast
        let bp = parse_cli_subcommand(&s(&[
            "board",
            "post",
            "--topic=status",
            "--no-broadcast",
            "--",
            "-leading",
            "dash",
            "msg",
        ]))
        .unwrap()
        .unwrap();
        assert_eq!(bp["type"], "plan_board_post");
        assert_eq!(bp["topic"], "status");
        assert_eq!(bp["broadcast"], false);
        assert_eq!(bp["message"], "-leading dash msg");

        // board post --stdin
        let bp_stdin = parse_cli_subcommand_with_stdin(&s(&["board", "post", "--stdin"]), || {
            Ok("line1\nline2".to_string())
        })
        .unwrap()
        .unwrap();
        assert_eq!(bp_stdin["topic"], "general");
        assert_eq!(bp_stdin["broadcast"], true);
        assert_eq!(bp_stdin["message"], "line1\nline2");

        // board post --kind status defaults to non-broadcast (host default),
        // unless --broadcast is passed explicitly.
        let bp_status =
            parse_cli_subcommand(&s(&["board", "post", "--kind", "status", "status msg"]))
                .unwrap()
                .unwrap();
        assert_eq!(bp_status["kind"], "status");
        assert_eq!(bp_status["broadcast"], false);
        let bp_status_broadcast = parse_cli_subcommand(&s(&[
            "board",
            "post",
            "--kind",
            "status",
            "--broadcast",
            "status msg",
        ]))
        .unwrap()
        .unwrap();
        assert_eq!(bp_status_broadcast["broadcast"], true);

        // Reject --stdin combined with positional args.
        assert!(
            parse_cli_subcommand_with_stdin(&s(&["board", "post", "--stdin", "extra"]), || {
                Ok("from stdin".to_string())
            })
            .unwrap()
            .is_err()
        );

        // sessions list
        let sl = parse_cli_subcommand(&s(&["sessions", "list", "--json"]))
            .unwrap()
            .unwrap();
        assert_eq!(sl["type"], "session_list_live");
        assert_eq!(sl["json"], true);

        // sessions read (positional, --terminal, flags, validation)
        let sr_pos = parse_cli_subcommand(&s(&[
            "sessions",
            "read",
            "sess-abc",
            "--limit=10",
            "--offset",
            "5",
            "--include-tool-results",
            "--json",
        ]))
        .unwrap()
        .unwrap();
        assert_eq!(sr_pos["type"], "session_read");
        assert_eq!(sr_pos["targetSessionId"], "sess-abc");
        assert_eq!(sr_pos["limit"], 10);
        assert_eq!(sr_pos["offset"], 5);
        assert_eq!(sr_pos["includeToolResults"], true);
        assert_eq!(sr_pos["json"], true);

        let sr_term = parse_cli_subcommand(&s(&["sessions", "read", "--terminal", "term-1"]))
            .unwrap()
            .unwrap();
        assert_eq!(sr_term["type"], "session_read");
        assert_eq!(sr_term["targetTerminalId"], "term-1");
        assert!(
            parse_cli_subcommand(&s(&[
                "sessions",
                "read",
                "--terminal=term-1",
                "--session=sess-1",
            ]))
            .unwrap()
            .is_err()
        );
        assert!(
            parse_cli_subcommand(&s(&["sessions", "read"]))
                .unwrap()
                .is_err()
        );

        // sessions search
        let sq = parse_cli_subcommand(&s(&[
            "sessions", "search", "--limit", "5", "oauth", "pkce", "--json",
        ]))
        .unwrap()
        .unwrap();
        assert_eq!(sq["type"], "session_search");
        assert_eq!(sq["query"], "oauth pkce");
        assert_eq!(sq["limit"], 5);
        assert_eq!(sq["json"], true);
        assert!(
            parse_cli_subcommand(&s(&["sessions", "search"]))
                .unwrap()
                .is_err()
        );

        // sessions send: --terminal and --session mutually exclusive
        assert!(
            parse_cli_subcommand(&s(&[
                "sessions",
                "send",
                "--terminal=term-1",
                "--session",
                "sess-1",
                "hi",
            ]))
            .unwrap()
            .is_err()
        );
        assert!(
            parse_cli_subcommand(&s(&["sessions", "send", "hi"]))
                .unwrap()
                .is_err()
        );
        let ss = parse_cli_subcommand_with_stdin(
            &s(&["sessions", "send", "--terminal=term-2", "--stdin"]),
            || Ok("hello\npeer".to_string()),
        )
        .unwrap()
        .unwrap();
        assert_eq!(ss["type"], "session_send");
        assert_eq!(ss["targetTerminalId"], "term-2");
        assert_eq!(ss["message"], "hello\npeer");
        assert!(ss.get("notifyOnDone").is_none());

        let ss_notify = parse_cli_subcommand(&s(&[
            "sessions",
            "send",
            "--terminal",
            "term-2",
            "--notify-on-done",
            "ping",
        ]))
        .unwrap()
        .unwrap();
        assert_eq!(ss_notify["notifyOnDone"], true);
        assert_eq!(ss_notify["message"], "ping");
        assert!(
            parse_cli_subcommand(&s(&[
                "sessions",
                "send",
                "--terminal",
                "term-2",
                "--notify-on-done=yes",
                "ping",
            ]))
            .unwrap()
            .is_err()
        );

        // sessions close
        let sc = parse_cli_subcommand(&s(&[
            "sessions",
            "close",
            "--terminal",
            "term-3",
            "--session=sess-3",
            "--force",
        ]))
        .unwrap()
        .unwrap();
        assert_eq!(sc["type"], "session_close");
        assert_eq!(sc["targetTerminalId"], "term-3");
        assert_eq!(sc["targetSessionId"], "sess-3");
        assert_eq!(sc["force"], true);
        assert!(
            parse_cli_subcommand(&s(&["sessions", "close"]))
                .unwrap()
                .is_err()
        );

        // handoff and sessions spawn/handoff/new
        let ho = parse_cli_subcommand(&s(&[
            "handoff",
            "--target",
            "claude",
            "--model=claude-sonnet-5",
            "--effort",
            "high",
            "--title",
            "API worker",
            "--no-focus",
            "--no-notify",
            "--path",
            "src/api",
            "--path=src/types.rs",
            "--json",
            "Implement",
            "endpoint",
        ]))
        .unwrap()
        .unwrap();
        assert_eq!(ho["type"], "handoff");
        assert_eq!(ho["target"], "claude");
        assert_eq!(ho["model"], "claude-sonnet-5");
        assert_eq!(ho["effort"], "high");
        assert_eq!(ho["title"], "API worker");
        assert_eq!(ho["focus"], false);
        assert_eq!(ho["notifyParent"], false);
        assert_eq!(ho["paths"], json!(["src/api", "src/types.rs"]));
        assert_eq!(ho["json"], true);
        assert_eq!(ho["prompt"], "Implement endpoint");

        let sp = parse_cli_subcommand_with_stdin(
            &s(&["sessions", "spawn", "--target=agy", "--no-focus", "--stdin"]),
            || Ok("Audit auth flow".to_string()),
        )
        .unwrap()
        .unwrap();
        assert_eq!(sp["type"], "handoff");
        assert_eq!(sp["target"], "gemini");
        assert_eq!(sp["focus"], false);
        assert_eq!(sp["notifyParent"], true);
        assert_eq!(sp["prompt"], "Audit auth flow");

        // Unknown subcommands/flags must return Some(Err(_)) instead of launching a new GUI instance.
        for unknown in [
            &["spawn", "do", "work"][..],
            &["new", "session"][..],
            &["--prompt", "hello"][..],
            &["bogus-cmd"][..],
        ] {
            let res = parse_cli_subcommand(&s(unknown));
            assert!(
                matches!(res, Some(Err(_))),
                "expected Some(Err(_)) for {unknown:?}, got {res:?}"
            );
        }

        // Legitimate GUI launch flags still return None.
        for gui in [
            &[][..],
            &["--snap", "/tmp/a.png"][..],
            &["--scene", "workspace"][..],
            &["--project", "/tmp/repo"][..],
            &["-psn_0_123456"][..],
        ] {
            assert!(
                parse_cli_subcommand(&s(gui)).is_none(),
                "expected None for GUI args {gui:?}"
            );
        }
    }

    #[test]
    fn parses_board_tasks_claims_and_inbox_subcommands() {
        let s = |items: &[&str]| -> Vec<String> { items.iter().map(|v| v.to_string()).collect() };

        let post = parse_cli_subcommand(&s(&[
            "board",
            "post",
            "--topic",
            "api",
            "--kind",
            "contract",
            "--expected-revision",
            "2",
            "--notify",
            "term-2",
            "--json",
            "Schema",
            "ready",
        ]))
        .unwrap()
        .unwrap();
        assert_eq!(post["type"], "plan_board_post");
        assert_eq!(post["expectedRevision"], 2);
        assert_eq!(post["notifyTerminals"], json!(["term-2"]));
        assert_eq!(post["json"], true);

        let del = parse_cli_subcommand(&s(&["board", "delete", "--topic", "api", "--json"]))
            .unwrap()
            .unwrap();
        assert_eq!(del["type"], "plan_board_delete");
        assert_eq!(del["topic"], "api");

        let add = parse_cli_subcommand(&s(&[
            "board",
            "task",
            "add",
            "--id",
            "t-api",
            "--path",
            "src/api.rs",
            "--depends-on",
            "t-schema",
            "--model",
            "muse-ember-1.1",
            "--replace",
            "Build",
            "API",
        ]))
        .unwrap()
        .unwrap();
        assert_eq!(add["type"], "plan_task_add");
        assert_eq!(add["replace"], true);
        assert_eq!(add["tasks"][0]["id"], "t-api");
        assert_eq!(add["tasks"][0]["paths"], json!(["src/api.rs"]));
        assert_eq!(add["tasks"][0]["dependsOn"], json!(["t-schema"]));
        assert_eq!(add["tasks"][0]["text"], "Build API");

        let claim_next = parse_cli_subcommand(&s(&["board", "task", "claim-next", "--json"]))
            .unwrap()
            .unwrap();
        assert_eq!(claim_next["type"], "plan_task_claim_next");

        let wait = parse_cli_subcommand(&s(&[
            "board",
            "task",
            "wait",
            "--task-id",
            "t-schema",
            "--mode",
            "any",
            "--until",
            "review",
            "--reason",
            "waiting",
        ]))
        .unwrap()
        .unwrap();
        assert_eq!(wait["type"], "plan_task_wait");
        assert_eq!(wait["taskIds"], json!(["t-schema"]));
        assert_eq!(wait["mode"], "any");
        assert_eq!(wait["until"], "review");

        let review = parse_cli_subcommand(&s(&[
            "board",
            "task",
            "review",
            "--id",
            "t-api",
            "--reviewer",
            "term-3",
            "All",
            "tests",
            "green",
        ]))
        .unwrap()
        .unwrap();
        assert_eq!(review["type"], "plan_task_submit_review");
        assert_eq!(review["reviewerTerminalId"], "term-3");
        assert_eq!(review["summary"], "All tests green");

        let done = parse_cli_subcommand(&s(&[
            "board",
            "task",
            "complete",
            "--id",
            "t-api",
            "--outcome",
            "done",
        ]))
        .unwrap()
        .unwrap();
        assert_eq!(done["type"], "plan_task_complete");
        assert_eq!(done["outcome"], "done");
        assert!(done.get("notifyOnDone").is_none());

        let reopen = parse_cli_subcommand(&s(&[
            "board",
            "task",
            "complete",
            "--id",
            "t-api",
            "--outcome",
            "reopen",
            "--message",
            "fix edge case",
            "--no-notify-on-done",
        ]))
        .unwrap()
        .unwrap();
        assert_eq!(reopen["type"], "plan_task_complete");
        assert_eq!(reopen["outcome"], "reopen");
        assert_eq!(reopen["message"], "fix edge case");
        assert_eq!(reopen["notifyOnDone"], false);

        let dispatch = parse_cli_subcommand(&s(&[
            "board", "dispatch", "--target", "muse", "--id", "t-api", "--focus",
        ]))
        .unwrap()
        .unwrap();
        assert_eq!(dispatch["type"], "plan_task_dispatch");
        assert_eq!(dispatch["target"], "muse");
        assert_eq!(dispatch["taskId"], "t-api");
        assert_eq!(dispatch["focus"], true);

        let claims_acq = parse_cli_subcommand(&s(&[
            "claims", "acquire", "--reason", "refactor", "src/a.rs", "src/b.rs",
        ]))
        .unwrap()
        .unwrap();
        assert_eq!(claims_acq["type"], "claims_acquire");
        assert_eq!(claims_acq["paths"], json!(["src/a.rs", "src/b.rs"]));
        assert_eq!(claims_acq["reason"], "refactor");

        let claims_rel = parse_cli_subcommand(&s(&["claims", "release"]))
            .unwrap()
            .unwrap();
        assert_eq!(claims_rel["type"], "claims_release");

        let inbox_peek = parse_cli_subcommand(&s(&["inbox", "--peek", "--json"]))
            .unwrap()
            .unwrap();
        assert_eq!(inbox_peek["type"], "inbox_read");
        assert_eq!(inbox_peek["drain"], false);
        assert_eq!(inbox_peek["json"], true);

        // Edge cases: `--` passthrough, empty flag values, and conflicting `--tasks-json`.
        let dash_acquire = parse_cli_subcommand(&s(&["claims", "acquire", "--", "-weird.rs"]))
            .unwrap()
            .unwrap();
        assert_eq!(dash_acquire["paths"], json!(["-weird.rs"]));

        let dash_release = parse_cli_subcommand(&s(&["claims", "release", "--", "-weird.rs"]))
            .unwrap()
            .unwrap();
        assert_eq!(dash_release["paths"], json!(["-weird.rs"]));

        let dash_wait = parse_cli_subcommand(&s(&["board", "task", "wait", "--", "-id-1"]))
            .unwrap()
            .unwrap();
        assert_eq!(dash_wait["taskIds"], json!(["-id-1"]));

        assert!(
            parse_cli_subcommand(&s(&["board", "task", "add", "--tasks-json", "[]"]))
                .unwrap()
                .is_err()
        );
        assert!(
            parse_cli_subcommand(&s(&[
                "board",
                "task",
                "add",
                "--tasks-json",
                r#"[{"text":"a"}]"#,
                "--id",
                "t1",
            ]))
            .unwrap()
            .is_err()
        );
        assert!(
            parse_cli_subcommand(&s(&["board", "post", "--notify", "   ", "hello"]))
                .unwrap()
                .is_err()
        );

        let inv_add = parse_cli_subcommand(&s(&[
            "board",
            "task",
            "add",
            "--id",
            "wal",
            "--invariant",
            "fsync before index",
            "--invariant",
            "reject zero-len",
            "--reviewer-target",
            "claude",
            "--reviewer-model",
            "claude-opus-4-6",
            "Build WAL",
        ]))
        .unwrap()
        .unwrap();
        assert_eq!(inv_add["type"], "plan_task_add");
        assert_eq!(
            inv_add["tasks"][0]["invariants"],
            json!(["fsync before index", "reject zero-len"])
        );
        assert_eq!(inv_add["tasks"][0]["reviewerTarget"], "claude");
        assert_eq!(inv_add["tasks"][0]["reviewerModel"], "claude-opus-4-6");
        assert!(
            parse_cli_subcommand(&s(&[
                "board",
                "task",
                "add",
                "--reviewer-target",
                "unknown-cli",
                "Build WAL",
            ]))
            .unwrap()
            .is_err()
        );
        assert!(
            parse_cli_subcommand(&s(&[
                "board",
                "task",
                "add",
                "--reviewer-model",
                "bad model with spaces",
                "Build WAL",
            ]))
            .unwrap()
            .is_err()
        );
        assert!(
            parse_cli_subcommand(&s(&[
                "board",
                "task",
                "add",
                "--tasks-json",
                r#"[{"text":"a"}]"#,
                "--invariant",
                "x",
            ]))
            .unwrap()
            .is_err()
        );
        let q_post = parse_cli_subcommand(&s(&[
            "board",
            "post",
            "--topic",
            "question:auth",
            "--kind",
            "question",
            "Should expired tokens return 401 or 403?",
        ]))
        .unwrap()
        .unwrap();
        assert_eq!(q_post["kind"], "question");
        assert_eq!(q_post["broadcast"], true);
    }
}
