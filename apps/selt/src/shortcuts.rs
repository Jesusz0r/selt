//! Live shortcut recording, conflict validation, and dynamic shortcut dispatch
//! (`v0.1.80:src/settings-shortcuts.ts`).

use rune::{Key, KeyEvent, Tx};
use selt_shared::commands::{COMMAND_DEFINITIONS, default_shortcuts};
use selt_shared::preferences::AppPreferences;
use selt_terminal::state::TerminalTabKind;

use crate::app::{ActivePane, AppState};
use crate::menu::matches_chord;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct ShortcutRecorderState {
    pub(crate) command: Option<String>,
    pub(crate) feedback: Option<String>,
}

/// Resolve the active shortcut string for `cmd`, respecting user overrides in
/// `prefs.shortcuts` (including empty string `""` for explicitly unbound).
pub(crate) fn effective_shortcut<'a>(prefs: &'a AppPreferences, cmd: &str) -> &'a str {
    if let Some(val) = prefs.shortcuts.get(cmd) {
        return val.as_str();
    }
    COMMAND_DEFINITIONS
        .iter()
        .find(|d| d.command == cmd)
        .map(|d| d.default_shortcut)
        .unwrap_or("")
}

/// Convert an Electron/Selt shortcut (`CmdOrCtrl+Shift+P`, `F2`, `Alt+Up`)
/// into a Rune chord (`mod+shift+p`, `f2`, `alt+up`).
pub(crate) fn electron_to_rune_chord(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let mut parts = Vec::new();
    for seg in trimmed.split('+') {
        let token = seg.trim();
        let mapped = match token.to_ascii_lowercase().as_str() {
            "cmdorctrl" | "commandorcontrol" | "mod" => "mod",
            "ctrl" | "control" => "ctrl",
            "cmd" | "command" | "meta" | "super" => "cmd",
            "alt" | "option" => "alt",
            "shift" => "shift",
            "," | "comma" => "comma",
            "." | "period" => "period",
            "=" | "equal" | "plus" => "equal",
            "-" | "minus" => "minus",
            "[" | "bracketleft" => "bracketleft",
            "]" | "bracketright" => "bracketright",
            "tab" => "tab",
            "enter" | "return" => "enter",
            "backspace" => "backspace",
            "delete" => "delete",
            "up" | "arrowup" => "up",
            "down" | "arrowdown" => "down",
            "left" | "arrowleft" => "left",
            "right" | "arrowright" => "right",
            "space" => "space",
            other => {
                if other.len() == 1
                    || (other.starts_with('f')
                        && other[1..]
                            .parse::<u8>()
                            .is_ok_and(|n| (1..=12).contains(&n)))
                {
                    parts.push(other.to_string());
                    continue;
                }
                return None;
            }
        };
        parts.push(mapped.to_string());
    }
    (!parts.is_empty()).then(|| parts.join("+"))
}

/// Format a platform-aware human-readable shortcut label (`⌘K` on macOS, `Ctrl+K` elsewhere).
pub(crate) fn format_platform_shortcut(raw: &str) -> String {
    if raw.is_empty() {
        return "—".to_string();
    }
    if cfg!(target_os = "macos") {
        raw.replace("CmdOrCtrl+", "⌘")
            .replace("Shift+", "⇧")
            .replace("Alt+", "⌥")
            .replace("Ctrl+", "⌃")
    } else {
        raw.replace("CmdOrCtrl+", "Ctrl+")
    }
}

fn key_name_for_event(key: &Key) -> Option<String> {
    match key {
        Key::Text(s) => {
            let mut chars = s.chars();
            let c = chars.next()?;
            if chars.next().is_some() || c.is_control() {
                return None;
            }
            match c {
                ' ' => Some("Space".into()),
                ',' => Some(",".into()),
                '.' => Some(".".into()),
                '=' | '+' => Some("=".into()),
                '-' => Some("-".into()),
                '[' => Some("[".into()),
                ']' => Some("]".into()),
                ch if ch.is_ascii_alphanumeric() => Some(ch.to_ascii_uppercase().to_string()),
                _ => None,
            }
        }
        Key::Tab => Some("Tab".into()),
        Key::Enter => Some("Enter".into()),
        Key::Up => Some("Up".into()),
        Key::Down => Some("Down".into()),
        Key::Left => Some("Left".into()),
        Key::Right => Some("Right".into()),
        Key::Function(n) if (1..=12).contains(n) => Some(format!("F{n}")),
        _ => None,
    }
}

/// Convert a recorded `KeyEvent` to a canonical `CmdOrCtrl+...` string.
pub(crate) fn key_event_to_electron_shortcut(event: &KeyEvent) -> Result<String, &'static str> {
    let key_str = key_name_for_event(&event.key).ok_or("Unsupported key")?;
    let is_fn_key = matches!(event.key, Key::Function(_));
    let m = event.mods;
    let primary = if cfg!(target_os = "macos") {
        m.cmd
    } else {
        m.ctrl
    };
    let secondary_ctrl = cfg!(target_os = "macos") && m.ctrl;
    let has_mod = primary || secondary_ctrl || m.alt;

    if !is_fn_key && !has_mod {
        return Err("Use a modifier key (Cmd/Ctrl/Alt)");
    }

    let mut parts = Vec::new();
    if primary {
        parts.push("CmdOrCtrl");
    }
    if secondary_ctrl {
        parts.push("Ctrl");
    }
    if m.alt {
        parts.push("Alt");
    }
    if m.shift {
        parts.push("Shift");
    }
    parts.push(&key_str);
    Ok(parts.join("+"))
}

pub(crate) fn handle_shortcut_record_key(state: &mut AppState, event: &KeyEvent) -> bool {
    let Some(cmd) = state.shortcut_recorder.command.clone() else {
        return false;
    };
    if matches!(event.key, Key::Escape) {
        state.shortcut_recorder.command = None;
        state.shortcut_recorder.feedback = None;
        return true;
    }
    if matches!(event.key, Key::Backspace | Key::Delete)
        && !event.mods.cmd
        && !event.mods.ctrl
        && !event.mods.alt
    {
        state.update_prefs(|p| {
            p.shortcuts.insert(cmd.clone(), String::new());
        });
        state.shortcut_recorder.command = None;
        state.shortcut_recorder.feedback = Some("Shortcut cleared".into());
        return true;
    }
    match key_event_to_electron_shortcut(event) {
        Ok(recorded) => {
            // Check conflict against other commands.
            for def in COMMAND_DEFINITIONS {
                if def.command == cmd {
                    continue;
                }
                let existing = effective_shortcut(&state.prefs, def.command);
                if !existing.is_empty() && existing.eq_ignore_ascii_case(&recorded) {
                    state.shortcut_recorder.feedback =
                        Some(format!("{recorded} is already used by {}", def.label));
                    return true;
                }
            }
            state.update_prefs(|p| {
                p.shortcuts.insert(cmd.clone(), recorded.clone());
            });
            state.shortcut_recorder.command = None;
            state.shortcut_recorder.feedback = Some(format!("Bound {cmd} to {recorded}"));
            true
        }
        Err(msg) => {
            state.shortcut_recorder.feedback = Some(msg.to_string());
            true
        }
    }
}

pub(crate) fn restore_default_shortcuts(state: &mut AppState) {
    state.shortcut_recorder.command = None;
    state.update_prefs(|p| {
        p.shortcuts = default_shortcuts();
    });
    state.shortcut_recorder.feedback = Some("Restored default shortcuts".into());
}

fn is_tui_owned_chord(chord: &str) -> bool {
    if !cfg!(target_os = "macos") && chord == "mod+p" {
        return true;
    }
    matches!(chord, "ctrl+r" | "ctrl+p" | "ctrl+l")
}

/// Dispatch any command bound in `state.prefs.shortcuts` (falling back to defaults),
/// matching more-specific chords (more modifiers) first.
pub(crate) fn dispatch_custom_shortcuts(
    state: &mut AppState,
    event: &KeyEvent,
    tx: &mut Tx,
) -> bool {
    // Alt+Up / Alt+Down reorders projects when in explorer/rail or globally.
    if event.mods.alt && !event.mods.ctrl && !event.mods.cmd && !event.mods.shift {
        if matches!(event.key, Key::Up) && state.active_pane != ActivePane::Terminal {
            state.move_active_project(-1);
            return true;
        }
        if matches!(event.key, Key::Down) && state.active_pane != ActivePane::Terminal {
            state.move_active_project(1);
            return true;
        }
    }

    let mut candidates: Vec<(usize, String, &'static str)> = Vec::new();
    for def in COMMAND_DEFINITIONS {
        let raw = effective_shortcut(&state.prefs, def.command);
        // Edit commands are handled directly by focused inputs/menus unless customized.
        if matches!(
            def.command,
            "copy" | "cut" | "paste" | "select-all" | "undo" | "redo"
        ) && raw.eq_ignore_ascii_case(def.default_shortcut)
        {
            continue;
        }
        if let Some(chord) = electron_to_rune_chord(raw) {
            let specificity = chord.matches('+').count();
            candidates.push((specificity, chord, def.command));
        }
    }
    candidates.sort_by_key(|a| std::cmp::Reverse(a.0));

    let agent_terminal_focused = state.active_pane == ActivePane::Terminal
        && state.show_terminal
        && state
            .terminals
            .active_tab()
            .is_some_and(|t| matches!(t.kind, TerminalTabKind::Agent { .. }));

    for (_, chord, cmd) in candidates {
        if matches_chord(&chord, event, tx) {
            if agent_terminal_focused && is_tui_owned_chord(&chord) {
                return false;
            }
            let resolved_cmd = if cmd == "terminal-find" && state.active_pane == ActivePane::Editor
            {
                "find"
            } else {
                cmd
            };
            state.run_command(resolved_cmd, tx);
            return true;
        }
    }
    false
}
