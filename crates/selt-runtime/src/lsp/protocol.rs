//! LSP protocol types, RFC 3986 UTF-8 `file://` URI codecs, JSON-RPC framing,
//! and response parsers.

use std::fmt::Write as _;
use std::io::{self, BufRead};
use std::path::{Path, PathBuf};

use serde_json::Value;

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
pub(super) enum PendingMethod {
    Initialize,
    Hover,
    Definition,
    Completion,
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

fn is_uri_path_unreserved(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~' | b'/' | b':')
}

pub fn path_to_file_uri(path: &Path) -> String {
    let raw = path.to_string_lossy();
    let mut encoded = String::with_capacity(raw.len() + 16);
    for b in raw.as_bytes() {
        let b = if *b == b'\\' { b'/' } else { *b };
        if is_uri_path_unreserved(b) {
            encoded.push(char::from(b));
        } else {
            let _ = write!(&mut encoded, "%{b:02X}");
        }
    }
    if encoded.starts_with('/') {
        format!("file://{encoded}")
    } else {
        format!("file:///{encoded}")
    }
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn percent_decode_utf8(input: &str) -> Option<String> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2]))
        {
            out.push((hi << 4) | lo);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8(out).ok()
}

pub fn uri_to_rel_path(uri: &str, root: &Path) -> Option<String> {
    let raw = uri.strip_prefix("file://")?;
    let decoded = percent_decode_utf8(raw)?;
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

pub(super) const MAX_LSP_MESSAGE_BYTES: usize = 64 * 1024 * 1024;

#[derive(Debug)]
pub(super) enum RpcReadError {
    /// Exact `Content-Length` payload bytes were consumed so framing remains
    /// synchronized, but the payload was not valid JSON.
    MalformedJson(io::Error),
    /// Framing is lost (missing `Content-Length`, oversized `> 64 MiB` frame whose
    /// body was not consumed, or transport I/O error); reader must stop.
    Fatal(io::Error),
}

pub(super) fn read_rpc_message_checked(
    reader: &mut impl BufRead,
) -> Result<Option<Value>, RpcReadError> {
    let mut content_length: Option<usize> = None;
    loop {
        let mut line = String::new();
        let bytes = reader.read_line(&mut line).map_err(RpcReadError::Fatal)?;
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
        return Err(RpcReadError::Fatal(io::Error::new(
            io::ErrorKind::InvalidData,
            "missing Content-Length header",
        )));
    };
    if len > MAX_LSP_MESSAGE_BYTES {
        return Err(RpcReadError::Fatal(io::Error::new(
            io::ErrorKind::InvalidData,
            "LSP message exceeds 64 MiB limit",
        )));
    }
    let mut body = vec![0u8; len];
    reader.read_exact(&mut body).map_err(RpcReadError::Fatal)?;
    let val = serde_json::from_slice(&body)
        .map_err(|e| RpcReadError::MalformedJson(io::Error::new(io::ErrorKind::InvalidData, e)))?;
    Ok(Some(val))
}

pub fn read_rpc_message(reader: &mut impl BufRead) -> io::Result<Option<Value>> {
    match read_rpc_message_checked(reader) {
        Ok(val) => Ok(val),
        Err(RpcReadError::MalformedJson(e) | RpcReadError::Fatal(e)) => Err(e),
    }
}

pub(super) fn parse_diagnostics(rel_path: &str, raw: Option<&Value>) -> Vec<LspDiagnostic> {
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

pub(super) fn parse_hover(result: &Value) -> Option<String> {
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

pub(super) fn parse_locations(result: &Value, root: &Path) -> Vec<LspLocation> {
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

pub(super) fn parse_completions(result: &Value) -> Vec<LspCompletionItem> {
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
