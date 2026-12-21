//! Binary JSON-lines entrypoint for `selt-core` (used by integration tests and CLI debugging).
//!
//! Protocol: JSON-lines over stdin/stdout. Every request carries `op` and
//! `requestId`; every response carries `op: "<op>-result"`, `requestId`, and
//! `ok`. A failed op returns `error` with the reason.

use std::io::{self, BufRead, Write};

use serde_json::{Value, json};

fn stop_when_orphaned() {
    // The snapshot core is not a daemon. If the app is killed before it can
    // signal this process, init becomes the parent and the child must exit.
    std::thread::spawn(|| {
        loop {
            std::thread::sleep(std::time::Duration::from_secs(1));
            if unsafe { libc::getppid() } == 1 {
                let _ = writeln!(io::stderr(), "[core] parent exited; stopping");
                std::process::exit(0);
            }
        }
    });
}

fn main() {
    selt_shared::crash_log::install_panic_hook("selt-core", env!("CARGO_PKG_VERSION"));
    stop_when_orphaned();
    let stdin = std::io::stdin();
    let stdout = std::io::stdout();
    let mut out = io::BufWriter::with_capacity(64 * 1024, stdout.lock());
    for line in stdin.lock().lines() {
        let line = match line {
            Ok(line) => line,
            Err(_) => break,
        };
        if line.trim().is_empty() {
            continue;
        }
        let request: Value = match serde_json::from_str(&line) {
            Ok(value) => value,
            Err(_) => {
                // Answer every input line. The client times out and respawns.
                let response = json!({
                    "op": "error",
                    "requestId": Value::Null,
                    "ok": false,
                    "error": "invalid request json"
                });
                if serde_json::to_writer(&mut out, &response).is_err()
                    || out.write_all(b"\n").is_err()
                    || out.flush().is_err()
                {
                    break;
                }
                continue;
            }
        };
        let op = request.get("op").and_then(Value::as_str).unwrap_or("");
        let request_id = request
            .get("requestId")
            .and_then(Value::as_str)
            .unwrap_or("");
        let response = match selt_core::dispatch(op, &request) {
            Ok(payload) => {
                let mut response =
                    json!({ "op": format!("{op}-result"), "requestId": request_id, "ok": true });
                if let Some(obj) = payload.as_object() {
                    for (key, value) in obj {
                        // Payload keys must not overwrite the envelope.
                        if key == "op" || key == "requestId" || key == "ok" || key == "error" {
                            continue;
                        }
                        response[key] = value.clone();
                    }
                }
                response
            }
            Err(error) => {
                let stderr = io::stderr();
                let mut stderr = stderr.lock();
                let _ = writeln!(stderr, "[core] {op} failed: {error}");
                json!({ "op": format!("{op}-result"), "requestId": request_id, "ok": false, "error": error })
            }
        };
        if serde_json::to_writer(&mut out, &response).is_err()
            || out.write_all(b"\n").is_err()
            || out.flush().is_err()
        {
            break;
        }
    }
}
