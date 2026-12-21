//! Out-of-process browser sidecar (`selt-browser-engine`) over line-delimited JSONL stdio.

#![cfg_attr(not(feature = "cef"), forbid(unsafe_code))]

#[cfg(not(feature = "cef"))]
mod backend;
#[cfg(not(feature = "cef"))]
mod dom;
#[cfg(not(feature = "cef"))]
mod local_engine;
#[cfg(not(feature = "cef"))]
mod raster;

#[cfg(feature = "cef")]
mod cef_app;
#[cfg(feature = "cef")]
mod cef_backend;
#[cfg(feature = "cef")]
mod cef_dns;
#[cfg(feature = "cef")]
mod cef_dom;
#[cfg(feature = "cef")]
mod cef_handlers;
#[cfg(feature = "cef")]
mod cef_keys;
#[cfg(all(feature = "cef", target_os = "macos"))]
mod cef_mac;
#[cfg(feature = "cef")]
mod cef_requests;
#[cfg(feature = "cef")]
mod cef_scheduler;
#[cfg(feature = "cef")]
mod cef_state;

#[cfg(not(feature = "cef"))]
fn run_local_main() -> std::io::Result<()> {
    use std::io::{self, BufRead, BufWriter, Write};

    use backend::BrowserBackend;
    use selt_shared::web_preview::{BrowserEngineCommand, BrowserEngineEvent};

    fn emit(writer: &mut impl Write, event: &BrowserEngineEvent) -> io::Result<()> {
        serde_json::to_writer(&mut *writer, event).map_err(io::Error::other)?;
        writer.write_all(b"\n")?;
        writer.flush()
    }

    let mut backend = local_engine::LocalHttpBackend::default();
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

fn main() -> std::io::Result<()> {
    selt_shared::crash_log::install_panic_hook("selt-browser-engine", env!("CARGO_PKG_VERSION"));
    #[cfg(feature = "cef")]
    {
        cef_backend::run_cef_main()
    }
    #[cfg(not(feature = "cef"))]
    {
        run_local_main()
    }
}
