//! Bounded HTTP/HTTPS URL `fetch` tool (`ureq`).

use std::io::Read as _;
use std::time::Duration;

use serde_json::Value;
use ureq::Agent;
use url::Url;

use crate::tools::{ToolContext, ToolExecResult};

pub const FETCH_CAP_BYTES: usize = 32 * 1024;

pub fn run_fetch(_ctx: &ToolContext, input: &Value) -> ToolExecResult {
    let raw_url = input
        .get("url")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    let parsed = match Url::parse(raw_url) {
        Ok(u) => u,
        Err(e) => return ToolExecResult::refused(format!("error: invalid url '{raw_url}': {e}")),
    };
    if !matches!(parsed.scheme(), "http" | "https") {
        return ToolExecResult::refused("error: fetch only allows http:// or https:// URLs");
    }

    let config = Agent::config_builder()
        .http_status_as_error(false)
        .timeout_global(Some(Duration::from_secs(15)))
        .build();
    let agent = config.new_agent();

    match agent.get(parsed.as_str()).call() {
        Ok(resp) => {
            let status = resp.status().as_u16();
            let mut buf = Vec::new();
            let _ = resp
                .into_body()
                .into_reader()
                .take((FETCH_CAP_BYTES + 1) as u64)
                .read_to_end(&mut buf);
            let truncated = buf.len() > FETCH_CAP_BYTES;
            if truncated {
                buf.truncate(FETCH_CAP_BYTES);
            }
            let mut text = String::from_utf8_lossy(&buf).into_owned();
            if truncated {
                text.push_str(&format!("\n...[truncated at {FETCH_CAP_BYTES} bytes]"));
            }
            if (200..300).contains(&status) {
                ToolExecResult::ok(text)
            } else {
                ToolExecResult::err(format!("HTTP {status}:\n{text}"))
            }
        }
        Err(e) => ToolExecResult::err(format!("error: fetch failed: {e}")),
    }
}
