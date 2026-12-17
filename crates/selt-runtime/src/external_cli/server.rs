//! Local Unix-socket server receiving observational hook messages from
//! external CLIs. Per-terminal generation-bound tokens prevent spoofing or
//! stale-generation leakage.
//!
//! 1:1 port of `v0.1.80:electron/external-cli/hook-server.ts`.

use std::collections::HashMap;
use std::fs;
#[cfg(unix)]
use std::os::unix::io::OwnedFd;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;

use serde_json::Value;
use uuid::Uuid;

use super::ExternalCli;

pub const HOOK_MESSAGE_MAX_BYTES: usize = 256 * 1024;
pub const HOOK_HEAD_MAX_BYTES: usize = 32 * 1024;
pub const HOOK_TAIL_MAX_BYTES: usize = 16 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HookMessage {
    pub token: String,
    pub terminal_id: String,
    pub generation: u64,
    pub cli: Option<ExternalCli>,
    pub payload: Option<String>,
    pub head: Option<String>,
    pub tail: Option<String>,
}

#[derive(Debug, Clone)]
struct BoundToken {
    terminal_id: String,
    generation: u64,
}

/// Prefer a per-process socket under `data_dir`; fall back to a private tmpdir
/// if `sun_path` would exceed macOS/Linux limits (>100 bytes).
pub fn hook_socket_path(data_dir: &Path, pid: u32) -> PathBuf {
    let preferred = data_dir.join(format!("external-hook-{pid}.sock"));
    if preferred.to_string_lossy().len() <= 100 {
        return preferred;
    }
    let dir = std::env::temp_dir().join(format!("selt-external-hook-{}", Uuid::new_v4().simple()));
    let _ = fs::create_dir_all(&dir);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&dir, fs::Permissions::from_mode(0o700));
    }
    dir.join("hook.sock")
}

pub struct HookServer {
    socket_path: PathBuf,
    tokens: Arc<Mutex<HashMap<String, BoundToken>>>,
    inbox: Arc<Mutex<Vec<HookMessage>>>,
    stop: Arc<AtomicBool>,
    #[cfg(unix)]
    wake_write: Option<OwnedFd>,
    handle: Option<JoinHandle<()>>,
}

impl HookServer {
    pub fn socket_path(&self) -> &Path {
        &self.socket_path
    }

    pub fn issue(&self, terminal_id: &str, generation: u64) -> String {
        let token =
            format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple())[..48].to_string();
        if let Ok(mut map) = self.tokens.lock() {
            map.insert(
                token.clone(),
                BoundToken {
                    terminal_id: terminal_id.to_string(),
                    generation,
                },
            );
        }
        token
    }

    pub fn revoke(&self, terminal_id: &str) {
        if let Ok(mut map) = self.tokens.lock() {
            map.retain(|_, v| v.terminal_id != terminal_id);
        }
    }

    pub fn accept_raw(&self, raw: &str) -> Option<HookMessage> {
        accept_with_tokens(raw, &self.tokens)
    }

    pub fn drain(&self) -> Vec<HookMessage> {
        self.inbox
            .lock()
            .map(|mut q| std::mem::take(&mut *q))
            .unwrap_or_default()
    }

    /// Create an in-memory server token validator without binding a socket
    /// (for deterministic unit/UI tests).
    pub fn new_offline(socket_path: PathBuf) -> Self {
        Self {
            socket_path,
            tokens: Arc::new(Mutex::new(HashMap::new())),
            inbox: Arc::new(Mutex::new(Vec::new())),
            stop: Arc::new(AtomicBool::new(true)),
            #[cfg(unix)]
            wake_write: None,
            handle: None,
        }
    }

    #[cfg(unix)]
    pub fn start(
        socket_path: PathBuf,
        waker: Option<Arc<dyn Fn() + Send + Sync>>,
    ) -> Result<Self, String> {
        use std::io::Read;
        use std::os::unix::fs::PermissionsExt;
        use std::os::unix::net::UnixListener;
        use std::time::Duration;

        if let Some(parent) = socket_path.parent() {
            fs::create_dir_all(parent).map_err(|e| format!("create hook socket dir: {e}"))?;
            crate::cli_server::reap_stale_unix_sockets(parent, "external-hook-");
        }
        let _ = fs::remove_file(&socket_path);
        let listener =
            UnixListener::bind(&socket_path).map_err(|e| format!("bind hook socket: {e}"))?;
        let _ = fs::set_permissions(&socket_path, fs::Permissions::from_mode(0o600));

        let (wake_read, wake_write) = crate::cli_server::create_cloexec_pipe()
            .map_err(|e| format!("create hook wake pipe: {e}"))?;
        let tokens = Arc::new(Mutex::new(HashMap::new()));
        let inbox = Arc::new(Mutex::new(Vec::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let t_ref = tokens.clone();
        let i_ref = inbox.clone();
        let s_ref = stop.clone();

        let handle = std::thread::Builder::new()
            .name("selt-ext-hook-server".into())
            .spawn(move || {
                while crate::cli_server::wait_for_accept_or_shutdown(&listener, &wake_read, &s_ref)
                {
                    match listener.accept() {
                        Ok((mut stream, _)) => {
                            if s_ref.load(Ordering::Acquire) {
                                break;
                            }
                            let _ = stream.set_read_timeout(Some(Duration::from_millis(250)));
                            let mut buf = Vec::with_capacity(2048);
                            let mut chunk = [0u8; 4096];
                            loop {
                                match stream.read(&mut chunk) {
                                    Ok(0) => break,
                                    Ok(n) => {
                                        if buf.len() + n > HOOK_MESSAGE_MAX_BYTES {
                                            buf.clear();
                                            break;
                                        }
                                        buf.extend_from_slice(&chunk[..n]);
                                    }
                                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {
                                        continue;
                                    }
                                    Err(_) => break,
                                }
                            }
                            if let Ok(raw) = String::from_utf8(buf)
                                && let Some(msg) = accept_with_tokens(&raw, &t_ref)
                            {
                                if let Ok(mut q) = i_ref.lock() {
                                    q.push(msg);
                                }
                                if let Some(wake) = &waker {
                                    wake();
                                }
                            }
                        }
                        Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                        Err(_) => break,
                    }
                }
            })
            .map_err(|e| format!("spawn hook server thread: {e}"))?;

        Ok(Self {
            socket_path,
            tokens,
            inbox,
            stop,
            wake_write: Some(wake_write),
            handle: Some(handle),
        })
    }

    #[cfg(not(unix))]
    pub fn start(
        socket_path: PathBuf,
        _waker: Option<Arc<dyn Fn() + Send + Sync>>,
    ) -> Result<Self, String> {
        Ok(Self::new_offline(socket_path))
    }
}

impl Drop for HookServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        #[cfg(unix)]
        self.wake_write.take();
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
        if !self.socket_path.as_os_str().is_empty() {
            let _ = fs::remove_file(&self.socket_path);
        }
    }
}

fn accept_with_tokens(
    raw: &str,
    tokens: &Arc<Mutex<HashMap<String, BoundToken>>>,
) -> Option<HookMessage> {
    if raw.is_empty() || raw.len() > HOOK_MESSAGE_MAX_BYTES {
        return None;
    }
    let Value::Object(map) = serde_json::from_str::<Value>(raw).ok()? else {
        return None;
    };
    if map.get("v").and_then(Value::as_u64) != Some(1) {
        return None;
    }
    let token = map.get("token")?.as_str()?.to_string();
    let terminal_id = map.get("terminalId")?.as_str()?.to_string();
    let generation = map
        .get("generation")
        .and_then(Value::as_u64)
        .filter(|&g| g >= 1)?;

    let cli = match map.get("cli") {
        None => None,
        Some(v) => Some(ExternalCli::from_id(v.as_str()?)?),
    };

    let payload = map
        .get("payload")
        .and_then(Value::as_str)
        .map(str::to_string);
    let head = map.get("head").and_then(Value::as_str).map(str::to_string);
    let tail = map.get("tail").and_then(Value::as_str).map(str::to_string);
    if payload.is_none() && head.is_none() {
        return None;
    }
    if payload
        .as_ref()
        .is_some_and(|p| p.len() > HOOK_MESSAGE_MAX_BYTES)
        || head.as_ref().is_some_and(|h| h.len() > HOOK_HEAD_MAX_BYTES)
        || tail.as_ref().is_some_and(|t| t.len() > HOOK_TAIL_MAX_BYTES)
    {
        return None;
    }

    let bound = tokens.lock().ok()?.get(&token).cloned()?;
    if bound.terminal_id != terminal_id || bound.generation != generation {
        return None;
    }

    Some(HookMessage {
        token,
        terminal_id,
        generation,
        cli,
        payload,
        head,
        tail,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn token_validation_enforces_terminal_generation_and_revocation() {
        let srv = HookServer::new_offline(PathBuf::from("/tmp/offline.sock"));
        let tok = srv.issue("term-1", 2);

        let ok = format!(
            r#"{{"v":1,"token":"{tok}","terminalId":"term-1","generation":2,"cli":"claude","payload":"{{\"hook_event_name\":\"Stop\"}}"}}"#
        );
        assert!(srv.accept_raw(&ok).is_some());

        let wrong_gen = format!(
            r#"{{"v":1,"token":"{tok}","terminalId":"term-1","generation":1,"cli":"claude","payload":"{{}}"}}"#
        );
        assert!(srv.accept_raw(&wrong_gen).is_none());

        let wrong_term = format!(
            r#"{{"v":1,"token":"{tok}","terminalId":"term-2","generation":2,"cli":"claude","payload":"{{}}"}}"#
        );
        assert!(srv.accept_raw(&wrong_term).is_none());

        let bad_cli = format!(
            r#"{{"v":1,"token":"{tok}","terminalId":"term-1","generation":2,"cli":"unknown","payload":"{{}}"}}"#
        );
        assert!(srv.accept_raw(&bad_cli).is_none());

        srv.revoke("term-1");
        assert!(srv.accept_raw(&ok).is_none());
    }

    #[cfg(unix)]
    #[test]
    fn blocking_unix_socket_receives_delayed_hook_and_drops_cleanly() {
        use std::io::Write;
        use std::os::unix::net::UnixStream;
        use std::time::Duration;

        let sock =
            std::env::temp_dir().join(format!("selt-hook-test-{}.sock", Uuid::new_v4().simple()));
        let woke = Arc::new(AtomicBool::new(false));
        let woke_c = Arc::clone(&woke);
        let srv = HookServer::start(
            sock.clone(),
            Some(Arc::new(move || {
                woke_c.store(true, Ordering::SeqCst);
            })),
        )
        .unwrap();
        let tok = srv.issue("term-1", 1);

        // Connect and pause briefly before writing to verify accepted socket is blocking
        // (would fail with WouldBlock on macOS if listener had O_NONBLOCK).
        let mut client = UnixStream::connect(srv.socket_path()).unwrap();
        std::thread::sleep(Duration::from_millis(20));
        let payload = format!(
            r#"{{"v":1,"token":"{tok}","terminalId":"term-1","generation":1,"cli":"claude","payload":"{{\"hook_event_name\":\"Stop\"}}"}}"#
        );
        client.write_all(payload.as_bytes()).unwrap();
        drop(client);

        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        let mut drained = Vec::new();
        while std::time::Instant::now() < deadline {
            drained = srv.drain();
            if !drained.is_empty() {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(drained.len(), 1);
        assert_eq!(drained[0].terminal_id, "term-1");
        assert!(woke.load(Ordering::SeqCst));

        // Drop must wake the blocking accept() and exit cleanly.
        drop(srv);
        assert!(!sock.exists());
    }
}
