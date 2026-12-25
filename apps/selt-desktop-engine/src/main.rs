//! Out-of-process Desktop Computer Use engine for Selt.
//!
//! Speaks newline-delimited JSON (`DesktopEngineCommand` / `DesktopEngineEvent`) over stdio.
//! All cross-surface algorithms (`TileGrid`, `CausalSettleMachine`, `MenuGraph`, `IconHash`,
//! `ScreenTextMap`, `IntentQuery`, `MagneticSnap`, `UiMemory`, `ProceduralReflex`) run in safe
//! Rust via `selt-computer`. Native macOS FFI is isolated strictly inside `src/macos/`.

#![cfg_attr(not(target_os = "macos"), forbid(unsafe_code))]

mod backend;
mod engine;
#[cfg(target_os = "macos")]
mod macos;
mod mock;

use std::io::{self, BufRead, BufWriter, Write};

use selt_shared::desktop_use::{DesktopEngineCommand, DesktopEngineEvent};

use crate::backend::DesktopBackend;
use crate::engine::DesktopEngine;

fn emit(out: &mut BufWriter<io::StdoutLock<'_>>, ev: &DesktopEngineEvent) -> io::Result<()> {
    serde_json::to_writer(&mut *out, ev).map_err(io::Error::other)?;
    out.write_all(b"\n")?;
    out.flush()
}

fn run_loop<B: DesktopBackend>(mut engine: DesktopEngine<B>) -> io::Result<()> {
    let stdin = io::stdin();
    let stdout = io::stdout();
    let mut out = BufWriter::new(stdout.lock());

    emit(
        &mut out,
        &DesktopEngineEvent::Ready {
            backend: engine.backend_name().to_string(),
            capabilities: engine.capabilities_json(),
        },
    )?;

    for line in stdin.lock().lines() {
        let raw = line?;
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        match serde_json::from_str::<DesktopEngineCommand>(trimmed) {
            Ok(DesktopEngineCommand::Shutdown) => break,
            Ok(cmd) => {
                let ev = engine.handle_command(cmd);
                emit(&mut out, &ev)?;
            }
            Err(err) => {
                emit(
                    &mut out,
                    &DesktopEngineEvent::Fault {
                        message: format!("Invalid desktop command JSON: {err}"),
                    },
                )?;
            }
        }
    }
    Ok(())
}

fn main() -> io::Result<()> {
    let force_mock = std::env::args().any(|a| a == "--mock")
        || std::env::var_os("SELT_DESKTOP_MOCK").is_some_and(|v| v == "1");

    if force_mock {
        return run_loop(DesktopEngine::new(mock::MockDesktopBackend::new()));
    }

    #[cfg(target_os = "macos")]
    {
        run_loop(DesktopEngine::new(macos::MacosDesktopBackend::new()))
    }

    #[cfg(not(target_os = "macos"))]
    {
        run_loop(DesktopEngine::new(mock::MockDesktopBackend::new_stub()))
    }
}
