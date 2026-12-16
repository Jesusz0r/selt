//! Lazy out-of-process `selt-browser-engine` process wrapper with clean teardown.

use std::io::{BufRead, BufReader, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use selt_shared::web_preview::{BrowserEngineCommand, BrowserEngineEvent};

use crate::terminal::{WakeCallback, sanitize_child_env};

pub(crate) struct BrowserEngineProcess {
    child: Child,
    stdin: Option<BufWriter<ChildStdin>>,
    rx: Receiver<BrowserEngineEvent>,
    reader_thread: Option<JoinHandle<()>>,
    backend_name: String,
}

impl BrowserEngineProcess {
    pub(crate) fn spawn(
        waker: Option<WakeCallback>,
        cache_dir: Option<&Path>,
    ) -> Result<Self, String> {
        let bin = resolve_browser_engine_bin()?;
        let mut cmd = Command::new(&bin);
        cmd.stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit());
        cmd.env_clear();
        for (k, v) in sanitize_child_env(&[]) {
            cmd.env(k, v);
        }
        if let Some(dir) = cache_dir {
            cmd.env("SELT_PREVIEW_CACHE_DIR", dir);
        }

        let mut child = cmd
            .spawn()
            .map_err(|e| format!("Failed to launch {}: {e}", bin.display()))?;
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| "Missing sidecar stdin pipe".to_string())?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| "Missing sidecar stdout pipe".to_string())?;

        let (tx, rx) = mpsc::channel();
        let reader_thread = thread::Builder::new()
            .name("selt-browser-engine-stdout".to_string())
            .spawn(move || {
                let reader = BufReader::new(stdout);
                for line in reader.lines() {
                    let Ok(line) = line else {
                        break;
                    };
                    let trimmed = line.trim();
                    if trimmed.is_empty() {
                        continue;
                    }
                    if let Ok(event) = serde_json::from_str::<BrowserEngineEvent>(trimmed) {
                        let _ = tx.send(event);
                        if let Some(wake) = &waker {
                            wake();
                        }
                    }
                }
            })
            .map_err(|e| format!("Failed to spawn sidecar reader thread: {e}"))?;

        Ok(Self {
            child,
            stdin: Some(BufWriter::new(stdin)),
            rx,
            reader_thread: Some(reader_thread),
            backend_name: "local-http".to_string(),
        })
    }

    pub(crate) fn send(&mut self, cmd: &BrowserEngineCommand) -> Result<(), String> {
        let Some(stdin) = self.stdin.as_mut() else {
            return Err("Browser engine stdin is closed".to_string());
        };
        serde_json::to_writer(&mut *stdin, cmd)
            .map_err(|e| format!("Failed to encode sidecar command: {e}"))?;
        stdin
            .write_all(b"\n")
            .and_then(|()| stdin.flush())
            .map_err(|e| format!("Failed to write command to sidecar: {e}"))
    }

    pub(crate) fn drain_events(&mut self) -> Vec<BrowserEngineEvent> {
        let mut events = Vec::new();
        while let Ok(ev) = self.rx.try_recv() {
            if let BrowserEngineEvent::Ready { backend } = &ev {
                self.backend_name = backend.clone();
            }
            events.push(ev);
        }
        events
    }

    pub(crate) fn recv_timeout(&mut self, timeout: Duration) -> Option<BrowserEngineEvent> {
        let ev = self.rx.recv_timeout(timeout).ok()?;
        if let BrowserEngineEvent::Ready { backend } = &ev {
            self.backend_name = backend.clone();
        }
        Some(ev)
    }

    pub(crate) fn is_alive(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(None))
    }

    pub(crate) fn backend_name(&self) -> &str {
        &self.backend_name
    }
}

impl Drop for BrowserEngineProcess {
    fn drop(&mut self) {
        let _ = self.send(&BrowserEngineCommand::Shutdown);
        self.stdin.take();
        let deadline = Instant::now() + Duration::from_millis(1500);
        while Instant::now() < deadline {
            if matches!(self.child.try_wait(), Ok(Some(_)) | Err(_)) {
                if let Some(handle) = self.reader_thread.take() {
                    let _ = handle.join();
                }
                return;
            }
            thread::sleep(Duration::from_millis(10));
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
        if let Some(handle) = self.reader_thread.take() {
            let _ = handle.join();
        }
    }
}

fn browser_engine_candidate_in(dir: &std::path::Path) -> Option<PathBuf> {
    let bin_name = if cfg!(windows) {
        "selt-browser-engine.exe"
    } else {
        "selt-browser-engine"
    };

    #[cfg(target_os = "macos")]
    {
        let bundled = dir
            .join("SeltBrowserEngine.app")
            .join("Contents")
            .join("MacOS")
            .join(bin_name);
        if bundled.is_file() {
            return Some(bundled);
        }
    }

    let plain = dir.join(bin_name);
    plain.is_file().then_some(plain)
}

pub fn resolve_browser_engine_bin() -> Result<PathBuf, String> {
    if let Ok(explicit) = std::env::var("SELT_BROWSER_ENGINE_BIN") {
        let trimmed = explicit.trim();
        if !trimmed.is_empty() {
            let path = PathBuf::from(trimmed);
            if path.is_file() {
                return Ok(path);
            }
            return Err(format!(
                "SELT_BROWSER_ENGINE_BIN does not point to an executable file: {trimmed}"
            ));
        }
    }

    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
    {
        if let Some(found) = browser_engine_candidate_in(dir) {
            return Ok(found);
        }
        // Unit test executables live in `target/debug/deps/`; packaged macOS
        // apps place nested helper `.app` bundles under `Contents/Frameworks/`;
        // packaged Linux tarballs bundle CEF + sidecar under `lib/selt-browser-engine/`.
        if let Some(parent) = dir.parent() {
            if let Some(found) = browser_engine_candidate_in(&parent.join("Frameworks")) {
                return Ok(found);
            }
            if let Some(found) =
                browser_engine_candidate_in(&parent.join("lib").join("selt-browser-engine"))
            {
                return Ok(found);
            }
            if let Some(found) = browser_engine_candidate_in(parent) {
                return Ok(found);
            }
        }
    }

    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    if let Some(root) = manifest_dir.parent().and_then(|p| p.parent()) {
        for profile in ["debug", "release"] {
            if let Some(found) = browser_engine_candidate_in(&root.join("target").join(profile)) {
                return Ok(found);
            }
        }
    }

    Err("Could not locate selt-browser-engine binary (build it with `cargo build -p selt-browser-engine`)".to_string())
}
