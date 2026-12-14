//! Authenticated local Unix-domain IPC server for agent `preview` tool calls.

use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use selt_shared::web_preview::{PreviewAgentRequest, PreviewAgentResponse};
use serde::{Deserialize, Serialize};

use crate::preview::manager::WebPreviewManager;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PreviewIpcEnvelope {
    pub token: String,
    pub request: PreviewAgentRequest,
}

pub struct PreviewIpcServer {
    socket_path: PathBuf,
    token: String,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl PreviewIpcServer {
    pub fn bind(
        socket_path: PathBuf,
        token: String,
        manager: Arc<Mutex<WebPreviewManager>>,
    ) -> Result<Self, String> {
        if let Some(parent) = socket_path.parent() {
            fs::create_dir_all(parent)
                .map_err(|e| format!("Failed to create preview IPC socket dir: {e}"))?;
        }
        let _ = fs::remove_file(&socket_path);
        let listener = UnixListener::bind(&socket_path)
            .map_err(|e| format!("Failed to bind preview IPC socket: {e}"))?;
        let _ = fs::set_permissions(&socket_path, fs::Permissions::from_mode(0o600));
        listener
            .set_nonblocking(true)
            .map_err(|e| format!("Failed to configure nonblocking preview IPC socket: {e}"))?;

        let stop = Arc::new(AtomicBool::new(false));
        let stop_flag = Arc::clone(&stop);
        let expected_token = token.clone();
        let thread = thread::Builder::new()
            .name("selt-preview-ipc".to_string())
            .spawn(move || {
                while !stop_flag.load(Ordering::Relaxed) {
                    match listener.accept() {
                        Ok((stream, _)) => {
                            let _ = stream.set_nonblocking(false);
                            handle_client(stream, &expected_token, &manager);
                        }
                        Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                            thread::sleep(Duration::from_millis(15));
                        }
                        Err(_) => break,
                    }
                }
            })
            .map_err(|e| format!("Failed to spawn preview IPC thread: {e}"))?;

        Ok(Self {
            socket_path,
            token,
            stop,
            thread: Some(thread),
        })
    }

    pub fn socket_path(&self) -> &Path {
        &self.socket_path
    }

    pub fn token(&self) -> &str {
        &self.token
    }
}

impl Drop for PreviewIpcServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
        let _ = fs::remove_file(&self.socket_path);
    }
}

const MAX_IPC_LINE_BYTES: usize = 256 * 1024;
const IPC_IO_TIMEOUT: Duration = Duration::from_secs(2);

fn handle_client(
    mut stream: UnixStream,
    expected_token: &str,
    manager: &Arc<Mutex<WebPreviewManager>>,
) {
    let _ = stream.set_read_timeout(Some(IPC_IO_TIMEOUT));
    let _ = stream.set_write_timeout(Some(IPC_IO_TIMEOUT));
    let reader_stream = match stream.try_clone() {
        Ok(s) => s,
        Err(_) => return,
    };
    let mut reader = BufReader::new(reader_stream.take(MAX_IPC_LINE_BYTES as u64 + 1));
    let mut line = String::new();
    match reader.read_line(&mut line) {
        Ok(0) => return,
        Ok(_) if line.len() > MAX_IPC_LINE_BYTES => {
            let response = PreviewAgentResponse::err("Preview IPC payload too large");
            if let Ok(encoded) = serde_json::to_string(&response) {
                let _ = stream.write_all(encoded.as_bytes());
                let _ = stream.write_all(b"\n");
                let _ = stream.flush();
            }
            return;
        }
        Ok(_) => {}
        Err(err) => {
            let response = PreviewAgentResponse::err(format!("Preview IPC read failed: {err}"));
            if let Ok(encoded) = serde_json::to_string(&response) {
                let _ = stream.write_all(encoded.as_bytes());
                let _ = stream.write_all(b"\n");
                let _ = stream.flush();
            }
            return;
        }
    }

    let response = match serde_json::from_str::<PreviewIpcEnvelope>(line.trim()) {
        Ok(env) if env.token == expected_token => {
            let mut mgr = manager.lock().unwrap_or_else(|e| e.into_inner());
            mgr.handle_agent_request(env.request)
        }
        Ok(_) => PreviewAgentResponse::err("Unauthorized preview IPC token"),
        Err(err) => PreviewAgentResponse::err(format!("Malformed preview IPC payload: {err}")),
    };

    if let Ok(encoded) = serde_json::to_string(&response) {
        let _ = stream.write_all(encoded.as_bytes());
        let _ = stream.write_all(b"\n");
        let _ = stream.flush();
    }
}
