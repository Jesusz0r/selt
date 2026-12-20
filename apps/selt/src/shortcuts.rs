//! Live shortcut recording, conflict validation, and dynamic shortcut dispatch
//! (`v0.1.80:src/settings-shortcuts.ts`).

use rune::{Key, KeyEvent, Tx};
use selt_shared::commands::{COMMAND_DEFINITIONS, default_shortcuts};
use selt_shared::preferences::AppPreferences;
use selt_terminal::state::TerminalTabKind;

use crate::app::{ActiveModal, ActivePane, AppState, RightPane};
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
/// into a canonical Rune chord (`mod+shift+p`, `f2`, `alt+up`) with deterministic modifier order.
pub(crate) fn electron_to_rune_chord(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let (mut has_mod, mut has_ctrl, mut has_cmd, mut has_alt, mut has_shift) =
        (false, false, false, false, false);
    let mut key_part: Option<String> = None;
    for seg in trimmed.split('+') {
        let token = seg.trim();
        match token.to_ascii_lowercase().as_str() {
            "cmdorctrl" | "commandorcontrol" | "mod" => has_mod = true,
            "ctrl" | "control" => has_ctrl = true,
            "cmd" | "command" | "meta" | "super" => has_cmd = true,
            "alt" | "option" => has_alt = true,
            "shift" => has_shift = true,
            "," | "comma" => key_part = Some("comma".into()),
            "." | "period" => key_part = Some("period".into()),
            "=" | "equal" | "plus" => key_part = Some("equal".into()),
            "-" | "minus" => key_part = Some("minus".into()),
            "[" | "bracketleft" => key_part = Some("bracketleft".into()),
            "]" | "bracketright" => key_part = Some("bracketright".into()),
            "tab" => key_part = Some("tab".into()),
            "enter" | "return" => key_part = Some("enter".into()),
            "backspace" => key_part = Some("backspace".into()),
            "delete" => key_part = Some("delete".into()),
            "up" | "arrowup" => key_part = Some("up".into()),
            "down" | "arrowdown" => key_part = Some("down".into()),
            "left" | "arrowleft" => key_part = Some("left".into()),
            "right" | "arrowright" => key_part = Some("right".into()),
            "space" => key_part = Some("space".into()),
            other => {
                if other.len() == 1
                    || (other.starts_with('f')
                        && other[1..]
                            .parse::<u8>()
                            .is_ok_and(|n| (1..=12).contains(&n)))
                {
                    key_part = Some(other.to_string());
                } else {
                    return None;
                }
            }
        }
    }
    let key_part = key_part?;
    let mut parts: Vec<String> = Vec::new();
    if has_mod {
        parts.push("mod".into());
    }
    if has_ctrl {
        parts.push("ctrl".into());
    }
    if has_cmd {
        parts.push("cmd".into());
    }
    if has_alt {
        parts.push("alt".into());
    }
    if has_shift {
        parts.push("shift".into());
    }
    parts.push(key_part);
    Some(parts.join("+"))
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

fn char_to_key_name(c: char) -> Option<String> {
    if c.is_control() {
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

fn key_name_for_event(key: &Key) -> Option<String> {
    match key {
        Key::Text(s) => {
            let mut chars = s.chars();
            let c = chars.next()?;
            if chars.next().is_some() {
                return None;
            }
            char_to_key_name(c)
        }
        Key::Command(c) => char_to_key_name(*c),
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
            let recorded_canon = electron_to_rune_chord(&recorded);
            // Check conflict against other commands using canonical modifier order.
            for def in COMMAND_DEFINITIONS {
                if def.command == cmd {
                    continue;
                }
                let existing = effective_shortcut(&state.prefs, def.command);
                if !existing.is_empty()
                    && (existing.eq_ignore_ascii_case(&recorded)
                        || (recorded_canon.is_some()
                            && electron_to_rune_chord(existing) == recorded_canon))
                {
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

/// Returns `true` when `event` matches a default shortcut that the user explicitly
/// cleared or rebound to another chord, preventing hardcoded native menu accelerators
/// from firing the old default action.
pub(crate) fn is_suppressed_default_shortcut(state: &AppState, event: &KeyEvent, tx: &Tx) -> bool {
    for def in COMMAND_DEFINITIONS {
        if !state.prefs.shortcuts.contains_key(def.command) {
            continue;
        }
        let Some(default_chord) = electron_to_rune_chord(def.default_shortcut) else {
            continue;
        };
        let effective_chord = electron_to_rune_chord(effective_shortcut(&state.prefs, def.command));
        if effective_chord.as_deref() != Some(default_chord.as_str())
            && matches_chord(&default_chord, event, tx)
        {
            return true;
        }
    }
    false
}

/// Returns `true` when `event` is a standard text-editing chord (`Cmd/Ctrl` + `C/X/V/A/Z/Shift+Z`)
/// that should remain available to focused inputs inside modals.
pub(crate) fn is_standard_edit_chord(event: &KeyEvent) -> bool {
    let primary_only = if cfg!(target_os = "macos") {
        event.mods.cmd && !event.mods.ctrl && !event.mods.alt
    } else {
        event.mods.ctrl && !event.mods.logo && !event.mods.alt
    };
    if !primary_only {
        return false;
    }
    if event.mods.shift {
        return event.is_command('z')
            || matches!(&event.key, Key::Text(s) if s.eq_ignore_ascii_case("z"));
    }
    ['c', 'x', 'v', 'a', 'z'].into_iter().any(|ch| {
        event.is_command(ch)
            || matches!(&event.key, Key::Text(s) if s.len() == 1 && s.eq_ignore_ascii_case(&ch.to_string()))
    })
}

fn handle_preview_shortcuts(state: &mut AppState, event: &KeyEvent, tx: &mut Tx) -> bool {
    if state.active_pane != ActivePane::Preview
        || state.right_pane != RightPane::Preview
        || state.terminal_fullscreen
        || state.active_modal != ActiveModal::None
    {
        return false;
    }
    if matches!(event.key, Key::Escape) {
        let cleared_confirm = state.preview_confirm_clear_site.take().is_some();
        if !state.has_focused_text_input()
            && let Some(id) = state
                .previews
                .active_session()
                .filter(|s| s.state.loading)
                .map(|s| s.state.preview_id.clone())
        {
            state.previews.stop_loading(&id);
            return true;
        }
        if cleared_confirm {
            return true;
        }
    }
    let primary_only = if cfg!(target_os = "macos") {
        event.mods.cmd && !event.mods.ctrl && !event.mods.alt
    } else {
        event.mods.ctrl && !event.mods.logo && !event.mods.alt
    };
    if !primary_only {
        return false;
    }
    let is_char = |ch: char| {
        event.is_command(ch)
            || matches!(&event.key, Key::Text(s) if s.len() == 1 && s.chars().next().is_some_and(|c| c.eq_ignore_ascii_case(&ch)))
    };
    if is_char('=') || is_char('+') {
        if let Some(id) = state.active_preview_id() {
            state.previews.adjust_zoom(&id, 10);
        }
        return true;
    }
    if event.mods.shift {
        return false;
    }
    if is_char('l') {
        let len = state.preview_url_input.text.len();
        state.preview_url_input.set_selection(0, len);
        tx.focus("preview-url-input", false);
        return true;
    }
    if is_char('w') {
        if let Some(idx) = state.previews.active_index() {
            crate::hooks::close_preview_tab_at(state, idx, tx);
        } else {
            state.close_right_pane_completely();
            state.save_layout_prefs();
            state.focus_terminal_if_visible(tx);
        }
        return true;
    }
    if is_char('t') {
        crate::hooks::reset_preview_tab_transient_ui(state);
        state.open_new_preview_tab("http://localhost:3000");
        state.previews.sync_tab_visibility(true);
        if let Some(idx) = state.previews.active_index() {
            tx.scroll_into_view_in("preview-tabs-scroll", format!("preview-tab-{idx}"));
        }
        let len = state.preview_url_input.text.len();
        state.preview_url_input.set_selection(0, len);
        tx.focus("preview-url-input", false);
        return true;
    }
    if is_char('r') {
        state.preview_confirm_clear_site = None;
        if !state.guard_preview_busy()
            && let Some(id) = state.active_preview_id()
            && let Err(err) = state.previews.reload(&id)
        {
            state.push_toast(crate::notifications::ToastTone::Error, err);
        }
        return true;
    }
    if is_char('[') {
        state.preview_confirm_clear_site = None;
        if !state.guard_preview_busy()
            && let Some(id) = state.active_preview_id()
            && let Err(err) = state.previews.back(&id)
        {
            state.push_toast(crate::notifications::ToastTone::Error, err);
        }
        return true;
    }
    if is_char(']') {
        state.preview_confirm_clear_site = None;
        if !state.guard_preview_busy()
            && let Some(id) = state.active_preview_id()
            && let Err(err) = state.previews.forward(&id)
        {
            state.push_toast(crate::notifications::ToastTone::Error, err);
        }
        return true;
    }
    if is_char('f') && !state.has_focused_text_input() {
        // Prevent hijacking terminal find while interacting with Web Preview.
        return true;
    }
    if is_char('-') {
        if let Some(id) = state.active_preview_id() {
            state.previews.adjust_zoom(&id, -10);
        }
        return true;
    }
    if is_char('0') {
        if let Some(id) = state.active_preview_id() {
            state.previews.reset_zoom(&id);
        }
        return true;
    }
    false
}

/// Dispatch any command bound in `state.prefs.shortcuts` (falling back to defaults),
/// matching more-specific chords (more modifiers) first.
pub(crate) fn dispatch_custom_shortcuts(
    state: &mut AppState,
    event: &KeyEvent,
    tx: &mut Tx,
) -> bool {
    if state.palette.open {
        return false;
    }
    if matches!(
        state.active_modal,
        ActiveModal::Settings | ActiveModal::Attention
    ) {
        let allowed = if state.active_modal == ActiveModal::Settings {
            "open-settings"
        } else {
            "attention"
        };
        if let Some(chord) = electron_to_rune_chord(effective_shortcut(&state.prefs, allowed))
            && matches_chord(&chord, event, tx)
        {
            state.run_command(allowed, tx);
            return true;
        }
        return false;
    }

    if handle_preview_shortcuts(state, event, tx) {
        return true;
    }

    // Alt+Up / Alt+Down reorders projects only when outside Terminal and no text/code input is focused.
    if event.mods.alt
        && !event.mods.ctrl
        && !event.mods.cmd
        && !event.mods.shift
        && !matches!(state.active_pane, ActivePane::Terminal | ActivePane::Shell)
        && !state.has_focused_text_input()
    {
        if matches!(event.key, Key::Up) {
            state.move_active_project(-1);
            return true;
        }
        if matches!(event.key, Key::Down) {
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
            let resolved_cmd = if cmd == "terminal-find"
                && matches!(state.active_pane, ActivePane::Editor | ActivePane::Shell)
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
