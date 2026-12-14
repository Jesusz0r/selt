//! Bounded incremental Server-Sent Events (SSE) parser (`v0.1.80:openai-compat/sse.ts`).

use std::io::BufRead;

pub const MAX_SSE_EVENT_BYTES: usize = 4 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SseFrame {
    pub event: Option<String>,
    pub data: String,
}

/// Read SSE frames from a buffered reader, enforcing a 4 MiB event size bound.
pub struct SseReader<R> {
    reader: R,
    line_buf: String,
    event_name: Option<String>,
    data_buf: String,
}

impl<R: BufRead> SseReader<R> {
    pub fn new(reader: R) -> Self {
        Self {
            reader,
            line_buf: String::new(),
            event_name: None,
            data_buf: String::new(),
        }
    }

    pub fn next_frame(&mut self) -> Result<Option<SseFrame>, String> {
        loop {
            self.line_buf.clear();
            let n = self
                .reader
                .read_line(&mut self.line_buf)
                .map_err(|e| format!("io: SSE stream read error: {e}"))?;
            if n == 0 {
                if self.data_buf.is_empty() {
                    return Ok(None);
                }
                let data = std::mem::take(&mut self.data_buf);
                let event = self.event_name.take();
                if data.trim() == "[DONE]" {
                    return Ok(None);
                }
                return Ok(Some(SseFrame { event, data }));
            }

            let line = self.line_buf.trim_end_matches(['\r', '\n']);
            if line.is_empty() {
                if !self.data_buf.is_empty() {
                    let data = std::mem::take(&mut self.data_buf);
                    let event = self.event_name.take();
                    if data.trim() == "[DONE]" {
                        return Ok(None);
                    }
                    return Ok(Some(SseFrame { event, data }));
                }
                self.event_name = None;
                continue;
            }
            if line.starts_with(':') {
                continue;
            }

            let (field, raw_val) = match line.split_once(':') {
                Some((k, v)) => (k, v.strip_prefix(' ').unwrap_or(v)),
                None => (line, ""),
            };
            match field {
                "event" => {
                    if raw_val.len() <= 256 {
                        self.event_name = Some(raw_val.to_string());
                    }
                }
                "data" => {
                    if !self.data_buf.is_empty() {
                        self.data_buf.push('\n');
                    }
                    if self.data_buf.len().saturating_add(raw_val.len()) > MAX_SSE_EVENT_BYTES {
                        return Err("SSE event exceeded 4 MiB buffer limit".to_string());
                    }
                    self.data_buf.push_str(raw_val);
                }
                _ => {}
            }
        }
    }
}
