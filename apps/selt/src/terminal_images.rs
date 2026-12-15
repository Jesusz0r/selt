//! Image clipboard paste and drag-and-drop staging into core agent terminals
//! (`v0.1.80:electron/terminal-drop.ts` + `electron/main.ts`).

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use selt_terminal::drop::format_terminal_drop;
use selt_terminal::state::TerminalTabKind;

use crate::app::{ActivePane, AppState};

const MAX_DROP_IMAGE_BYTES: u64 = 10 * 1024 * 1024;
static IMAGE_SEQ: AtomicU64 = AtomicU64::new(1);

fn detect_image_ext_by_magic(bytes: &[u8]) -> Option<&'static str> {
    if bytes.len() >= 8 && &bytes[..8] == b"\x89PNG\r\n\x1a\n" {
        return Some("png");
    }
    if bytes.len() >= 3 && &bytes[..3] == b"\xff\xd8\xff" {
        return Some("jpg");
    }
    if bytes.len() >= 6 && (&bytes[..6] == b"GIF87a" || &bytes[..6] == b"GIF89a") {
        return Some("gif");
    }
    if bytes.len() >= 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        return Some("webp");
    }
    None
}

fn has_image_extension(path: &Path) -> bool {
    let Some(ext) = path.extension().and_then(|e| e.to_str()) else {
        return false;
    };
    matches!(
        ext.to_ascii_lowercase().as_str(),
        "png" | "jpg" | "jpeg" | "gif" | "webp"
    )
}

fn write_pending_agent_image(
    events_dir: &Path,
    terminal_id: &str,
    bytes: &[u8],
    ext: &str,
) -> Result<PathBuf, String> {
    let dir = events_dir.join(format!("pending-images-{terminal_id}"));
    fs::create_dir_all(&dir).map_err(|e| format!("create pending images dir: {e}"))?;
    let ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let seq = IMAGE_SEQ.fetch_add(1, Ordering::Relaxed);
    let path = dir.join(format!("img-{ms}-{seq}.{ext}"));
    fs::write(&path, bytes).map_err(|e| format!("write pending image: {e}"))?;
    Ok(path)
}

pub(crate) fn stage_clipboard_image(state: &mut AppState, png_bytes: &[u8]) {
    if png_bytes.is_empty() || png_bytes.len() as u64 > MAX_DROP_IMAGE_BYTES {
        state.status_message = Some("Clipboard image rejected (empty or > 10 MB)".to_string());
        return;
    }
    let Some(events_dir) = state.terminals.events_dir().cloned() else {
        state.status_message = Some("No events dir configured for clipboard image".to_string());
        return;
    };
    let Some(tab) = state.terminals.active_tab_mut() else {
        return;
    };
    if !matches!(tab.kind, TerminalTabKind::Agent { .. }) {
        return;
    }
    let tab_id = tab.id.clone();
    if let Err(err) = write_pending_agent_image(&events_dir, &tab_id, png_bytes, "png") {
        state.status_message = Some(format!("Clipboard image failed: {err}"));
        return;
    }
    if let Some(pty) = tab.pty.as_mut() {
        let _ = pty.write_bytes(b"\x1b[201~");
    }
    state.active_pane = ActivePane::Terminal;
    state.status_message = Some("Attached clipboard image".to_string());
}

pub(crate) fn handle_terminal_drop(state: &mut AppState, paths: Vec<PathBuf>) {
    state.terminal_drop_hover = false;
    let Some(tab) = state.terminals.active_tab() else {
        state.status_message = Some("No active terminal to drop files into".to_string());
        return;
    };
    let tab_id = tab.id.clone();
    let cwd = tab.cwd.clone();
    let is_agent = matches!(tab.kind, TerminalTabKind::Agent { .. });
    if tab.exited_code.is_some() || tab.pty.is_none() {
        state.status_message = Some("Active terminal cannot accept input".to_string());
        return;
    }

    let mut existing = Vec::new();
    let mut missing = 0usize;
    for path in paths {
        if fs::symlink_metadata(&path).is_ok() {
            existing.push(path);
        } else {
            missing += 1;
        }
    }
    if existing.is_empty() {
        state.status_message = Some("Drop failed: file not found".to_string());
        return;
    }

    let mut staged_images = 0usize;
    let mut text_paths = Vec::new();
    let events_dir = state.terminals.events_dir().cloned();

    for path in existing {
        if is_agent
            && has_image_extension(&path)
            && let Some(ref dir) = events_dir
            && let Ok(meta) = fs::metadata(&path)
            && meta.is_file()
            && meta.len() > 0
            && meta.len() <= MAX_DROP_IMAGE_BYTES
            && let Ok(bytes) = fs::read(&path)
            && let Some(ext) = detect_image_ext_by_magic(&bytes)
            && write_pending_agent_image(dir, &tab_id, &bytes, ext).is_ok()
        {
            staged_images += 1;
            continue;
        }
        text_paths.push(path);
    }

    state.active_pane = ActivePane::Terminal;
    if staged_images > 0
        && let Some(tab) = state.terminals.active_tab_mut()
        && let Some(pty) = tab.pty.as_mut()
    {
        for _ in 0..staged_images {
            let _ = pty.write_bytes(b"\x1b[201~");
        }
    }

    let text_count = text_paths.len();
    if !text_paths.is_empty() {
        match format_terminal_drop(&text_paths, &cwd, is_agent) {
            Ok(text) => state.terminals.send_paste(&text),
            Err(err) => {
                state.status_message = Some(format!("Drop failed: {err}"));
                return;
            }
        }
    }

    let mut msg = match (staged_images, text_count) {
        (0, n) => format!("Inserted {n} dropped path{}", if n == 1 { "" } else { "s" }),
        (i, 0) => format!(
            "Attached {i} dropped image{}",
            if i == 1 { "" } else { "s" }
        ),
        (i, n) => format!("Attached {i} image(s) and inserted {n} path(s)"),
    };
    if missing > 0 {
        msg.push_str(&format!(" ({missing} missing skipped)"));
    }
    state.status_message = Some(msg);
}
