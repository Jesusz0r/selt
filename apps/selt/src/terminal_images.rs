//! Image clipboard paste and drag-and-drop staging into core agent terminals
//! (`v0.1.80:electron/terminal-drop.ts` + `electron/main.ts`).

use std::collections::HashSet;
use std::fs::{self, File};
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use selt_terminal::drop::format_terminal_drop;
use selt_terminal::state::TerminalTabKind;

use crate::app::{ActivePane, AppState};

const MAX_DROP_IMAGE_BYTES: u64 = 10 * 1024 * 1024;
const MAX_DROP_IMAGES_PER_BATCH: usize = 8;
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
    selt_shared::durable_write::durable_atomic_write(&path, bytes)
        .map_err(|e| format!("write pending image: {e}"))?;
    Ok(path)
}

pub(crate) fn stage_clipboard_image(state: &mut AppState, png_bytes: &[u8]) {
    if png_bytes.is_empty() || png_bytes.len() as u64 > MAX_DROP_IMAGE_BYTES {
        state.push_toast(
            crate::notifications::ToastTone::Warning,
            "Clipboard image rejected (empty or > 10 MB)",
        );
        return;
    }
    let Some(events_dir) = state.terminals.events_dir().cloned() else {
        state.push_toast(
            crate::notifications::ToastTone::Warning,
            "No events dir configured for clipboard image",
        );
        return;
    };
    let Some(tab) = state.terminals.active_tab_mut() else {
        return;
    };
    if !matches!(tab.kind, TerminalTabKind::Agent { .. })
        || tab.exited_code.is_some()
        || tab.pty.is_none()
    {
        state.push_toast(
            crate::notifications::ToastTone::Warning,
            "Active agent terminal cannot accept images",
        );
        return;
    }
    let tab_id = tab.id.clone();
    if let Err(err) = write_pending_agent_image(&events_dir, &tab_id, png_bytes, "png") {
        state.push_toast(
            crate::notifications::ToastTone::Error,
            format!("Clipboard image failed: {err}"),
        );
        return;
    }
    if let Some(pty) = tab.pty.as_mut() {
        let _ = pty.write_bytes(b"\x1b[201~");
    }
    state.active_pane = ActivePane::Terminal;
    state.push_info_toast("Attached clipboard image");
}

/// Stages a PNG exported from Web Preview into `terminal_id` when it is a live
/// core agent terminal with an attached PTY. Returns `Ok(true)` if staged,
/// `Ok(false)` if skipped (e.g. external CLI or headless test without a PTY),
/// or `Err` on validation/I/O failure. Caller emits any user-facing toast.
pub(crate) fn stage_preview_image(
    state: &mut AppState,
    terminal_id: &str,
    png_bytes: &[u8],
) -> Result<bool, String> {
    if png_bytes.is_empty() || png_bytes.len() as u64 > MAX_DROP_IMAGE_BYTES {
        return Err("Preview image rejected (empty or > 10 MB)".to_string());
    }
    let Some(events_dir) = state.terminals.events_dir().cloned() else {
        return Ok(false);
    };
    let Some(tab) = state
        .terminals
        .tabs
        .iter_mut()
        .find(|t| t.id == terminal_id)
    else {
        return Ok(false);
    };
    if !matches!(tab.kind, TerminalTabKind::Agent { .. })
        || tab.exited_code.is_some()
        || tab.pty.is_none()
    {
        return Ok(false);
    }
    write_pending_agent_image(&events_dir, terminal_id, png_bytes, "png")?;
    if let Some(pty) = tab.pty.as_mut() {
        let _ = pty.write_bytes(b"\x1b[201~");
    }
    Ok(true)
}

pub(crate) fn handle_terminal_drop(state: &mut AppState, paths: Vec<PathBuf>) {
    state.terminal_drop_hover = false;
    let Some(tab) = state.terminals.active_tab() else {
        state.push_toast(
            crate::notifications::ToastTone::Warning,
            "No active terminal to drop files into",
        );
        return;
    };
    let tab_id = tab.id.clone();
    let cwd = tab.cwd.clone();
    let is_agent = matches!(tab.kind, TerminalTabKind::Agent { .. });
    if tab.exited_code.is_some() || tab.pty.is_none() {
        state.push_toast(
            crate::notifications::ToastTone::Warning,
            "Active terminal cannot accept input",
        );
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
        state.push_toast(
            crate::notifications::ToastTone::Error,
            "Drop failed: file not found",
        );
        return;
    }

    let mut staged_images = 0usize;
    let mut skipped_cap = 0usize;
    let mut text_paths = Vec::new();
    let mut seen_inodes: HashSet<(u64, u64)> = HashSet::new();
    let events_dir = state.terminals.events_dir().cloned();

    for path in existing {
        if is_agent
            && has_image_extension(&path)
            && let Some(ref dir) = events_dir
            && let Ok(lmeta) = fs::symlink_metadata(&path)
            && !lmeta.file_type().is_symlink()
            && lmeta.is_file()
            && lmeta.len() > 0
            && lmeta.len() <= MAX_DROP_IMAGE_BYTES
        {
            if staged_images >= MAX_DROP_IMAGES_PER_BATCH {
                skipped_cap += 1;
                continue;
            }
            if let Ok(file) = File::open(&path) {
                #[cfg(unix)]
                let inode_ok = {
                    use std::os::unix::fs::MetadataExt as _;
                    match file.metadata() {
                        Ok(fmeta) if fmeta.dev() == lmeta.dev() && fmeta.ino() == lmeta.ino() => {
                            seen_inodes.insert((fmeta.dev(), fmeta.ino()))
                        }
                        _ => false,
                    }
                };
                #[cfg(not(unix))]
                let inode_ok = {
                    let _ = &mut seen_inodes;
                    true
                };
                if inode_ok {
                    let mut bytes = Vec::with_capacity(lmeta.len() as usize);
                    if file
                        .take(MAX_DROP_IMAGE_BYTES + 1)
                        .read_to_end(&mut bytes)
                        .is_ok()
                        && bytes.len() as u64 <= MAX_DROP_IMAGE_BYTES
                        && let Some(ext) = detect_image_ext_by_magic(&bytes)
                        && write_pending_agent_image(dir, &tab_id, &bytes, ext).is_ok()
                    {
                        staged_images += 1;
                        continue;
                    }
                } else {
                    continue;
                }
            }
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
                state.push_toast(
                    crate::notifications::ToastTone::Error,
                    format!("Drop failed: {err}"),
                );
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
    if skipped_cap > 0 {
        msg.push_str(&format!(" ({skipped_cap} over 8-image cap skipped)"));
    }
    if skipped_cap > 0 {
        state.push_toast(crate::notifications::ToastTone::Warning, msg);
    } else {
        state.push_info_toast(msg);
    }
}
