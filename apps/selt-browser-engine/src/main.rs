//! Out-of-process browser sidecar (`selt-browser-engine`) over line-delimited JSONL stdio.

#![forbid(unsafe_code)]

mod backend;
mod cef_backend;
mod dom;
mod local_engine;
mod raster;

use std::io::{self, BufRead, BufWriter, Write};

use selt_shared::web_preview::{BrowserEngineCommand, BrowserEngineEvent};

use backend::BrowserBackend;

fn create_backend() -> Box<dyn BrowserBackend> {
    #[cfg(feature = "cef")]
    {
        Box::new(cef_backend::CefBackend)
    }
    #[cfg(not(feature = "cef"))]
    {
        Box::new(local_engine::LocalHttpBackend::default())
    }
}

fn emit(writer: &mut impl Write, event: &BrowserEngineEvent) -> io::Result<()> {
    serde_json::to_writer(&mut *writer, event).map_err(io::Error::other)?;
    writer.write_all(b"\n")?;
    writer.flush()
}

fn main() -> io::Result<()> {
    let mut backend = create_backend();
    let stdin = io::stdin();
    let stdout = io::stdout();
    let mut out = BufWriter::new(stdout.lock());

    emit(
        &mut out,
        &BrowserEngineEvent::Ready {
            backend: backend.backend_name().to_string(),
        },
    )?;

    for line in stdin.lock().lines() {
        let raw = line?;
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        let cmd: BrowserEngineCommand = match serde_json::from_str(trimmed) {
            Ok(cmd) => cmd,
            Err(err) => {
                emit(
                    &mut out,
                    &BrowserEngineEvent::Fault {
                        preview_id: None,
                        message: format!("Invalid command JSON: {err}"),
                    },
                )?;
                continue;
            }
        };
        let shutdown = matches!(cmd, BrowserEngineCommand::Shutdown);
        for ev in backend.handle(cmd) {
            emit(&mut out, &ev)?;
        }
        if shutdown {
            break;
        }
    }
    Ok(())
}
