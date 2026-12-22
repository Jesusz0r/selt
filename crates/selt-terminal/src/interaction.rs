//! Keyboard, mouse, wheel, selection, link, find, and agent-control handlers for `TerminalManager`.

use std::time::Instant;

use alacritty_terminal::term::TermMode;
use rune::tok::TextStyle;
use rune::{Ime, KeyEvent, Phase};
use selt_editor::kit::code_font_family;

use crate::input::{
    KeyEncodeResult, KeyboardEncodeContext, encode_key_event, encode_paste, encode_sgr_mouse,
};
use crate::links::TerminalLinkTarget;
use crate::state::{
    ActiveSelectionDrag, DEFAULT_CELL_WIDTH, DEFAULT_LINE_HEIGHT, TerminalManager, TerminalTabKind,
};

const WHEEL_IDLE_RESET_MS: u128 = 150;
const AUTOSCROLL_INTERVAL_MS: u128 = 45;

fn record_user_key_bytes(tab: &mut crate::state::TerminalTab, bytes: &[u8]) {
    if bytes == b"\x1b[5~" || bytes == b"\x1b[6~" {
        return;
    }
    tab.last_user_input_at = Some(Instant::now());
    if bytes == b"\r" || bytes == b"\n" || bytes == b"\x03" || bytes == b"\x15" {
        tab.user_input_dirty = false;
        return;
    }
    let is_editing_esc = matches!(
        bytes,
        b"\x1b[3~" | b"\x1b\x7f" | b"\x1bd" | b"\x1b\r" | b"\x1b[13;2u"
    );
    let is_printable_or_editing = !bytes.is_empty()
        && ((!bytes.starts_with(b"\x1b")
            && bytes
                .iter()
                .any(|&b| b >= 0x20 || matches!(b, 0x08 | 0x0b | 0x17)))
            || is_editing_esc);
    if is_printable_or_editing {
        tab.user_input_dirty = true;
    }
}

impl TerminalManager {
    pub fn has_active_ime_session(&self) -> bool {
        self.ime_preedit.is_some() || self.ime_pending_commit
    }

    pub fn send_key(&mut self, event: &KeyEvent) -> bool {
        self.ime_pending_commit = false;
        let Some(tab) = self.active_tab_mut() else {
            return false;
        };
        let ctx = KeyboardEncodeContext {
            mode: tab.emulator.mode_flags(),
            modifier_reporting: tab.emulator.modifier_reporting(),
            app_cursor: tab.emulator.application_cursor(),
        };
        match encode_key_event(event, ctx) {
            KeyEncodeResult::Swallow => true,
            KeyEncodeResult::Bubble => false,
            KeyEncodeResult::ScrollPage(dir) => {
                let page = (tab.rows as i32).saturating_sub(1).max(1);
                tab.emulator.scroll_lines(-dir * page);
                self.refresh_find();
                true
            }
            KeyEncodeResult::Bytes(bytes) => {
                if let Some(pty) = tab.pty.as_mut()
                    && pty.write_bytes(&bytes).is_ok()
                {
                    tab.emulator.clear_selection();
                    // Preserve agent selection across PageUp/PageDown scrolling.
                    if bytes != b"\x1b[5~" && bytes != b"\x1b[6~" {
                        tab.agent_selection_active = false;
                    }
                    record_user_key_bytes(tab, &bytes);
                    tab.emulator.scroll_to_bottom();
                    self.refresh_find();
                    true
                } else {
                    false
                }
            }
        }
    }

    pub fn handle_ime(&mut self, ime: &Ime) -> bool {
        match ime {
            Ime::Preedit(text, _, _) => {
                if text.is_empty() {
                    self.ime_pending_commit = self.ime_preedit.is_some();
                    self.ime_preedit = None;
                } else {
                    self.ime_preedit = Some(text.clone());
                    self.ime_pending_commit = false;
                    if let Some(tab) = self.active_tab_mut() {
                        tab.last_user_input_at = Some(Instant::now());
                    }
                }
                true
            }
            Ime::Commit(text) => {
                self.ime_preedit = None;
                self.ime_pending_commit = false;
                if text.is_empty() {
                    return true;
                }
                if let Some(tab) = self.active_tab_mut()
                    && let Some(pty) = tab.pty.as_mut()
                    && pty.write_bytes(text.as_bytes()).is_ok()
                {
                    tab.emulator.clear_selection();
                    tab.agent_selection_active = false;
                    tab.last_user_input_at = Some(Instant::now());
                    tab.user_input_dirty = true;
                    tab.emulator.scroll_to_bottom();
                }
                true
            }
            Ime::Disabled => {
                self.ime_preedit = None;
                self.ime_pending_commit = false;
                true
            }
            Ime::Enabled | Ime::Select(_) => true,
        }
    }

    pub fn cell_metrics(&self) -> (f32, f32) {
        let size = self.font_size.clamp(10, 20);
        let f = f32::from(size);
        let line_h = if size == 13 {
            DEFAULT_LINE_HEIGHT
        } else {
            (f * 1.38).round().max(12.0)
        };
        let epoch = rune::text::font_epoch();
        if let Some((cached_size, cached_family, cached_epoch, cached_w)) =
            &*self.cached_cell_width.borrow()
            && *cached_size == size
            && *cached_family == self.font_family
            && *cached_epoch == epoch
        {
            return (*cached_w, line_h);
        }
        let mono = TextStyle::new(f, 400.0).family(code_font_family(&self.font_family));
        let measured = rune::text::advance("MMMMMMMMMM", mono) / 10.0;
        let fallback = if size == 13 {
            DEFAULT_CELL_WIDTH
        } else {
            f * 0.60
        };
        let cell_w = if measured.is_finite() && measured >= 2.0 {
            measured
        } else {
            fallback
        };
        *self.cached_cell_width.borrow_mut() =
            Some((size, self.font_family.clone(), epoch, cell_w));
        (cell_w, line_h)
    }

    pub fn last_viewport_width(&self) -> f32 {
        self.last_viewport_px.map(|(w, _)| w).unwrap_or(640.0)
    }

    pub fn pixel_to_cell(&self, x: f32, y: f32) -> (usize, usize, bool) {
        let (cell_w, line_h) = self.cell_metrics();
        let px = (x - 12.0).max(0.0);
        let py = (y - 10.0).max(0.0);
        let col_f = px / cell_w;
        let col = col_f.floor() as usize;
        let row = (py / line_h).floor() as usize;
        let right_half = col_f.fract() >= 0.5;
        (row, col, right_half)
    }

    pub fn link_at_pixel(&self, x: f32, y: f32) -> Option<TerminalLinkTarget> {
        let (row, col, _) = self.pixel_to_cell(x, y);
        self.active_tab()?.emulator.link_at_viewport_cell(row, col)
    }

    fn active_is_core_agent_alt(&self) -> bool {
        self.active_tab().is_some_and(|t| {
            matches!(t.kind, TerminalTabKind::Agent { .. })
                && t.emulator.mode_flags().contains(TermMode::ALT_SCREEN)
        })
    }

    pub(crate) fn is_in_agent_composer_band(&self, y: f32) -> bool {
        if !self.active_is_core_agent_alt() {
            return false;
        }
        let (_, line_h) = self.cell_metrics();
        let top = 12.0_f32;
        let viewport_h = self.last_viewport_px.map(|(_, h)| h).unwrap_or(480.0);
        let bottom_margin = (10.0 + line_h * 4.0).min((viewport_h * 0.35).max(12.0));
        let bottom = (viewport_h - bottom_margin).max(top + 20.0);
        y > bottom
    }

    fn edge_scroll_delta(&self, y: f32) -> i32 {
        let (_, line_h) = self.cell_metrics();
        let top = 12.0_f32;
        let viewport_h = self.last_viewport_px.map(|(_, h)| h).unwrap_or(480.0);
        // In native Agent alt-screen, the bottom ~4 rows are the fixed composer + status bar,
        // so dragging down into the composer should immediately auto-scroll the transcript.
        let bottom_margin = if self.active_is_core_agent_alt() {
            (10.0 + line_h * 4.0).min((viewport_h * 0.35).max(12.0))
        } else {
            12.0
        };
        let bottom = (viewport_h - bottom_margin).max(top + 20.0);
        if y < top {
            (((top - y) / 24.0).ceil() as i32).clamp(1, 4)
        } else if y > bottom {
            -(((y - bottom) / 24.0).ceil() as i32).clamp(1, 4)
        } else {
            0
        }
    }

    pub fn start_selection(&mut self, x: f32, y: f32, clicks: u32) {
        let (row, col, right_half) = self.pixel_to_cell(x, y);
        let had_selection_at_down = self.has_any_selection();
        let started_in_composer = self.is_in_agent_composer_band(y);
        self.active_drag = Some(ActiveSelectionDrag {
            start_x: x,
            start_y: y,
            x,
            y,
            edge_delta: 0,
            did_scroll: false,
            started_in_composer,
            had_selection_at_down,
        });
        if self.active_is_core_agent_alt() {
            if let Some(tab) = self.active_tab_mut() {
                tab.emulator.clear_selection();
                tab.agent_selection_active = clicks >= 2 && !started_in_composer;
                if let Some(pty) = tab.pty.as_mut() {
                    let target_col = col + usize::from(right_half && clicks <= 1);
                    let seq = format!("\x1b[?9003;{row};{target_col};{clicks}h");
                    let _ = pty.write_bytes(seq.as_bytes());
                }
            }
            return;
        }
        if let Some(tab) = self.active_tab_mut() {
            tab.emulator.start_selection(row, col, right_half, clicks);
        }
    }

    pub fn update_selection(&mut self, x: f32, y: f32) {
        let (row, col, right_half) = self.pixel_to_cell(x, y);
        let (start_x, start_y, did_scroll, started_in_composer, had_selection_at_down) = self
            .active_drag
            .map(|d| {
                (
                    d.start_x,
                    d.start_y,
                    d.did_scroll,
                    d.started_in_composer,
                    d.had_selection_at_down,
                )
            })
            .unwrap_or((x, y, false, false, false));
        let moved_enough = (x - start_x).hypot(y - start_y) >= 3.0;
        let edge_delta = if moved_enough && !started_in_composer {
            self.edge_scroll_delta(y)
        } else {
            0
        };
        self.active_drag = Some(ActiveSelectionDrag {
            start_x,
            start_y,
            x,
            y,
            edge_delta,
            did_scroll,
            started_in_composer,
            had_selection_at_down,
        });
        if self.active_is_core_agent_alt() {
            if started_in_composer && self.is_in_agent_composer_band(y) {
                return;
            }
            if let Some(tab) = self.active_tab_mut() {
                tab.agent_selection_active = true;
                if let Some(pty) = tab.pty.as_mut() {
                    let target_col = if y < 10.0 {
                        0
                    } else {
                        col + usize::from(right_half)
                    };
                    let seq = format!("\x1b[?9004;{row};{target_col}h");
                    let _ = pty.write_bytes(seq.as_bytes());
                }
            }
            return;
        }
        if let Some(tab) = self.active_tab_mut() {
            if y < 10.0 {
                tab.emulator.update_selection(0, 0, false);
            } else {
                tab.emulator.update_selection(row, col, right_half);
            }
        }
    }

    pub fn drag_did_scroll(&self) -> bool {
        self.active_drag.is_some_and(|d| d.did_scroll)
    }

    pub fn drag_had_selection(&self) -> bool {
        self.active_drag.is_some_and(|d| d.had_selection_at_down)
    }

    pub fn end_selection_drag(&mut self) {
        self.active_drag = None;
        self.last_autoscroll_at = None;
    }

    pub fn clear_selection(&mut self) {
        self.active_drag = None;
        self.last_autoscroll_at = None;
        if self.active_is_core_agent_alt()
            && let Some(tab) = self.active_tab_mut()
        {
            tab.agent_selection_active = false;
            if let Some(pty) = tab.pty.as_mut() {
                let _ = pty.write_bytes(b"\x1b[?9005h");
            }
        }
        if let Some(tab) = self.active_tab_mut() {
            tab.emulator.clear_selection();
        }
    }

    pub fn select_all(&mut self) {
        if self.active_is_core_agent_alt() {
            if let Some(tab) = self.active_tab_mut() {
                tab.emulator.clear_selection();
                tab.agent_selection_active = true;
                if let Some(pty) = tab.pty.as_mut() {
                    let _ = pty.write_bytes(b"\x1b[?9007h");
                }
            }
            return;
        }
        if let Some(tab) = self.active_tab_mut() {
            tab.emulator.select_all();
        }
    }

    pub fn request_agent_copy(&mut self) -> bool {
        if !self.active_is_core_agent_alt() {
            return false;
        }
        if let Some(tab) = self.active_tab_mut()
            && let Some(pty) = tab.pty.as_mut()
        {
            let _ = pty.write_bytes(b"\x1b[?9006h");
            return true;
        }
        false
    }

    pub fn has_any_selection(&self) -> bool {
        self.active_tab().is_some_and(|t| {
            t.emulator.has_selection()
                || (t.agent_selection_active && self.active_is_core_agent_alt())
        })
    }

    /// Periodic auto-scroll step while the user drags past the top or bottom viewport edge.
    pub fn tick_selection_autoscroll(&mut self) -> bool {
        let Some(drag) = self.active_drag else {
            return false;
        };
        if drag.edge_delta == 0 {
            return false;
        }
        let now = Instant::now();
        if let Some(prev) = self.last_autoscroll_at
            && now.duration_since(prev).as_millis() < AUTOSCROLL_INTERVAL_MS
        {
            return false;
        }
        self.last_autoscroll_at = Some(now);
        let (row, col, right_half) = self.pixel_to_cell(drag.x, drag.y);
        if self.active_is_core_agent_alt() {
            if let Some(d) = &mut self.active_drag {
                d.did_scroll = true;
            }
            if let Some(tab) = self.active_tab_mut() {
                tab.agent_selection_active = true;
                if let Some(pty) = tab.pty.as_mut() {
                    let btn = if drag.edge_delta > 0 { 64 } else { 65 };
                    let reps = if drag.edge_delta.abs() >= 3 { 2 } else { 1 };
                    let target_col = if drag.y < 10.0 {
                        0
                    } else {
                        col + usize::from(right_half)
                    };
                    let mut seq = format!("\x1b[<{btn};1;1M").repeat(reps);
                    seq.push_str(&format!("\x1b[?9004;{row};{target_col}h"));
                    let _ = pty.write_bytes(seq.as_bytes());
                }
            }
            return true;
        }
        if let Some(tab) = self.active_tab_mut() {
            let before = tab.emulator.display_offset();
            tab.emulator.scroll_lines(drag.edge_delta);
            if drag.y < 10.0 {
                tab.emulator.update_selection(0, 0, false);
            } else {
                tab.emulator.update_selection(row, col, right_half);
            }
            let moved = tab.emulator.display_offset() != before;
            if let Some(d) = &mut self.active_drag {
                if moved {
                    d.did_scroll = true;
                } else {
                    // Hit scrollback limit: stop spinning the 45ms wake loop until pointer moves.
                    d.edge_delta = 0;
                }
            }
            if moved {
                self.refresh_find();
            }
            return moved;
        }
        false
    }

    pub fn selected_text(&self) -> Option<String> {
        self.active_tab()?.emulator.selected_text()
    }

    pub fn open_find(&mut self) {
        let seed = self.selected_text();
        self.find.open_with_seed(seed);
        self.refresh_find();
    }

    pub fn close_find(&mut self) {
        self.find.close();
    }

    pub fn toggle_find(&mut self) -> bool {
        if self.find.open {
            self.find.close();
            false
        } else {
            self.open_find();
            true
        }
    }

    pub fn refresh_find(&mut self) {
        if !self.find.open {
            return;
        }
        if let Some(idx) = self.active
            && let Some(tab) = self.tabs.get(idx)
        {
            self.find
                .refresh_if_needed(&tab.id, tab.emulator.content_revision(), &tab.emulator);
        }
    }

    pub fn step_find(&mut self, dir: i32) {
        self.refresh_find();
        let Some(idx) = self.active else {
            return;
        };
        if let Some(tab) = self.tabs.get_mut(idx) {
            if dir < 0 {
                self.find.find_prev(&mut tab.emulator);
            } else if dir > 0 {
                self.find.find_next(&mut tab.emulator);
            } else if let Some(m) = self.find.active_match() {
                tab.emulator.scroll_to_grid_line(m.grid_line);
            }
        }
        self.refresh_find();
    }

    pub fn send_thinking_toggle(&mut self, visible: bool) {
        let seq = if visible {
            b"\x1b[?9001h"
        } else {
            b"\x1b[?9001l"
        };
        for tab in &mut self.tabs {
            if matches!(tab.kind, TerminalTabKind::Agent { .. })
                && let Some(pty) = tab.pty.as_mut()
            {
                let _ = pty.write_bytes(seq);
            }
        }
    }

    pub fn send_transcript_fold(&mut self, entry_id: u64) {
        if let Some(tab) = self.active_tab_mut()
            && matches!(tab.kind, TerminalTabKind::Agent { .. })
            && let Some(pty) = tab.pty.as_mut()
        {
            let seq = format!("\x1b[?9002;{entry_id}h");
            let _ = pty.write_bytes(seq.as_bytes());
        }
    }

    pub fn handle_wheel(&mut self, dy: f32, x: f32, y: f32) -> bool {
        if dy == 0.0 {
            return true;
        }
        let now = Instant::now();
        if self
            .wheel_last_at
            .is_some_and(|prev| now.duration_since(prev).as_millis() > WHEEL_IDLE_RESET_MS)
            || (self.wheel_accum_px > 0.0 && dy < 0.0)
            || (self.wheel_accum_px < 0.0 && dy > 0.0)
        {
            self.wheel_accum_px = 0.0;
        }
        self.wheel_last_at = Some(now);
        self.wheel_accum_px += dy;

        let line_h = (f32::from(self.font_size) * 1.35).round().max(16.0);
        let raw_steps = (self.wheel_accum_px / line_h).trunc() as i32;
        if raw_steps == 0 {
            return true;
        }
        self.wheel_accum_px -= (raw_steps as f32) * line_h;
        let steps = raw_steps.clamp(-8, 8);
        let (row, col, _) = self.pixel_to_cell(x, y);

        if let Some(d) = &mut self.active_drag {
            d.did_scroll = true;
        }
        let active_drag = self.active_drag;
        let drag_cell = active_drag.map(|d| self.pixel_to_cell(d.x, d.y));
        let Some(tab) = self.active_tab_mut() else {
            return true;
        };
        if matches!(tab.kind, TerminalTabKind::Agent { .. }) {
            let btn = if steps > 0 { 64 } else { 65 };
            let mut seq = format!("\x1b[<{btn};1;1M").repeat(steps.unsigned_abs() as usize);
            if let Some((drow, dcol, _)) = drag_cell {
                tab.agent_selection_active = true;
                seq.push_str(&format!("\x1b[?9004;{drow};{dcol}h"));
            }
            if let Some(pty) = tab.pty.as_mut() {
                let _ = pty.write_bytes(seq.as_bytes());
            }
            return true;
        }
        let mode = tab.emulator.mode_flags();
        let mouse_tracking = mode.intersects(
            TermMode::MOUSE_REPORT_CLICK | TermMode::MOUSE_DRAG | TermMode::MOUSE_MOTION,
        );
        if mouse_tracking {
            let btn = if steps > 0 { 64 } else { 65 };
            let one = encode_sgr_mouse(btn, col, row, false);
            let mut batch = Vec::with_capacity(one.len() * (steps.unsigned_abs() as usize));
            for _ in 0..steps.unsigned_abs() {
                batch.extend_from_slice(&one);
            }
            if let Some(pty) = tab.pty.as_mut() {
                let _ = pty.write_bytes(&batch);
            }
            return true;
        }
        if mode.contains(TermMode::ALT_SCREEN | TermMode::ALTERNATE_SCROLL) {
            let up = if tab.emulator.application_cursor() || mode.contains(TermMode::APP_CURSOR) {
                b"\x1bOA"
            } else {
                b"\x1b[A"
            };
            let down = if tab.emulator.application_cursor() || mode.contains(TermMode::APP_CURSOR) {
                b"\x1bOB"
            } else {
                b"\x1b[B"
            };
            let seq = if steps > 0 { up } else { down }.repeat(steps.unsigned_abs() as usize);
            if let Some(pty) = tab.pty.as_mut() {
                let _ = pty.write_bytes(&seq);
            }
            return true;
        }
        tab.emulator.scroll_lines(steps);
        if let Some((drow, dcol, dright)) = drag_cell {
            tab.emulator.update_selection(drow, dcol, dright);
        }
        self.refresh_find();
        true
    }

    pub fn handle_mouse_event(&mut self, phase: Phase, x: f32, y: f32, shift_held: bool) -> bool {
        if shift_held {
            return false;
        }
        let (row, col, _) = self.pixel_to_cell(x, y);
        let Some(tab) = self.active_tab_mut() else {
            return false;
        };
        if matches!(tab.kind, TerminalTabKind::Agent { .. }) {
            return false;
        }
        let mode = tab.emulator.mode_flags();
        if !mode.intersects(
            TermMode::MOUSE_REPORT_CLICK | TermMode::MOUSE_DRAG | TermMode::MOUSE_MOTION,
        ) {
            return false;
        }
        let bytes = match phase {
            Phase::Down => Some(encode_sgr_mouse(0, col, row, false)),
            Phase::Move if mode.intersects(TermMode::MOUSE_DRAG | TermMode::MOUSE_MOTION) => {
                Some(encode_sgr_mouse(32, col, row, false))
            }
            Phase::Up => Some(encode_sgr_mouse(0, col, row, true)),
            Phase::Move => None,
        };
        if let Some(bytes) = bytes
            && let Some(pty) = tab.pty.as_mut()
        {
            let _ = pty.write_bytes(&bytes);
        }
        true
    }

    pub fn clear_active_screen(&mut self) {
        if let Some(tab) = self.active_tab_mut() {
            tab.emulator.clear_screen();
        }
    }

    pub fn send_paste(&mut self, text: &str) {
        let Some(tab) = self.active_tab_mut() else {
            return;
        };
        let bracketed = tab
            .emulator
            .mode_flags()
            .contains(TermMode::BRACKETED_PASTE);
        let bytes = encode_paste(text, bracketed);
        if let Some(pty) = tab.pty.as_mut()
            && pty.write_bytes(&bytes).is_ok()
        {
            if !text.is_empty() {
                tab.last_user_input_at = Some(Instant::now());
                tab.user_input_dirty = true;
            }
            tab.emulator.scroll_to_bottom();
        }
    }

    /// Programmatically paste text into a specific tab (including background tabs)
    /// without mutating user-typing collision-guard state.
    pub fn send_paste_to_tab(&mut self, terminal_id: &str, text: &str) -> bool {
        let Some(tab) = self.tabs.iter_mut().find(|t| t.id == terminal_id) else {
            return false;
        };
        if tab.exited_code.is_some() {
            return false;
        }
        let bracketed = tab
            .emulator
            .mode_flags()
            .contains(TermMode::BRACKETED_PASTE);
        let bytes = encode_paste(text, bracketed);
        let Some(pty) = tab.pty.as_mut() else {
            return false;
        };
        pty.write_bytes(&bytes).is_ok()
    }

    /// Programmatically write raw bytes to a specific tab (including background tabs)
    /// without mutating user-typing collision-guard state.
    pub fn write_bytes_to_tab(&mut self, terminal_id: &str, bytes: &[u8]) -> bool {
        let Some(tab) = self.tabs.iter_mut().find(|t| t.id == terminal_id) else {
            return false;
        };
        if tab.exited_code.is_some() {
            return false;
        }
        let Some(pty) = tab.pty.as_mut() else {
            return false;
        };
        pty.write_bytes(bytes).is_ok()
    }

    pub fn send_interrupt(&mut self) {
        if let Some(tab) = self.active_tab_mut()
            && let Some(pty) = tab.pty.as_mut()
            && pty.send_interrupt().is_ok()
        {
            tab.last_user_input_at = Some(Instant::now());
            tab.user_input_dirty = false;
        }
    }

    pub fn scroll_active(&mut self, delta_lines: i32) {
        if let Some(tab) = self.active_tab_mut() {
            tab.emulator.scroll_lines(delta_lines);
        }
        self.refresh_find();
    }

    pub fn scroll_active_to_bottom(&mut self) {
        if let Some(tab) = self.active_tab_mut() {
            tab.emulator.scroll_to_bottom();
        }
        self.refresh_find();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn drag_past_top_edge_autoscrolls_and_expands_selection_across_scrollback() {
        let mut mgr = TerminalManager::new(None);
        let mut content = String::new();
        for i in 1..=60 {
            content.push_str(&format!("LINE_{i:02}_CONTENT\r\n"));
        }
        mgr.seed_demo_tab("shell", content.as_bytes());
        mgr.resize_active_to_pixels(640.0, 200.0);

        // Start selection near bottom of viewport, then drag above top edge (y = -20.0).
        mgr.start_selection(100.0, 160.0, 1);
        mgr.update_selection(20.0, -20.0);
        assert!(mgr.is_selection_autoscrolling());

        // Drive several auto-scroll ticks to scroll into history.
        let mut scrolled_ticks = 0;
        for _ in 0..8 {
            mgr.last_autoscroll_at = None;
            if mgr.tick_selection_autoscroll() {
                scrolled_ticks += 1;
            }
        }
        assert!(scrolled_ticks >= 3, "expected auto-scroll into scrollback");

        let copied = mgr
            .selected_text()
            .expect("expanded multi-screen selection");
        assert!(
            copied.lines().count() > mgr.active_tab().unwrap().rows as usize,
            "selection should span beyond a single viewport, got {} lines",
            copied.lines().count()
        );

        mgr.end_selection_drag();
        assert!(!mgr.is_selection_autoscrolling());
    }

    #[test]
    fn agent_alt_screen_composer_band_triggers_downward_autoscroll_and_tracks_did_scroll() {
        let mut mgr = TerminalManager::new(None);
        mgr.seed_demo_tab("agent", b"\x1b[?1049hTranscript line 1\r\n");
        if let Some(tab) = mgr.active_tab_mut() {
            tab.kind = TerminalTabKind::Agent {
                session_id: Some("sess-1".into()),
                session_file: None,
            };
        }
        mgr.resize_active_to_pixels(640.0, 400.0);

        // Dragging into the bottom composer area (e.g. y = 360 in a 400px viewport)
        // must immediately trigger downward auto-scroll (< 0) for Agent alt-screen tabs.
        mgr.start_selection(40.0, 80.0, 1);
        assert!(!mgr.drag_did_scroll());
        mgr.update_selection(40.0, 360.0);
        assert!(mgr.is_selection_autoscrolling());
        assert!(mgr.edge_scroll_delta(360.0) < 0);

        mgr.last_autoscroll_at = None;
        assert!(mgr.tick_selection_autoscroll());
        assert!(mgr.drag_did_scroll());
        assert!(mgr.has_any_selection());

        mgr.end_selection_drag();
        assert!(!mgr.is_selection_autoscrolling());
        assert!(!mgr.drag_did_scroll());
    }

    #[test]
    fn capped_find_steps_monotonically_forward_and_refreshes_on_scroll() {
        use rune::{Key, Mods};

        let mut mgr = TerminalManager::new(None);
        let mut content = String::new();
        for i in 0..300 {
            content.push_str(&format!("line-{i:03} needle\r\n"));
        }
        mgr.seed_demo_tab("shell", content.as_bytes());
        mgr.open_find();
        mgr.find.query.text = "needle".into();
        mgr.refresh_find();

        assert!(mgr.find.capped, "expected 300 matches to hit the 200 cap");
        assert_eq!(
            mgr.find.matches.len(),
            crate::find::MAX_TERMINAL_FIND_MATCHES
        );

        // Repeatedly step forward through scrollback until reaching the final match before wrap.
        // Every step must move strictly forward without ever jumping backwards when the capped
        // window shifts on scroll.
        let mut prev = mgr.find.active_match().cloned().expect("initial match");
        let mut steps_forward = 0usize;
        while prev.grid_line < 22 && steps_forward < 250 {
            mgr.step_find(1);
            let cur = mgr.find.active_match().cloned().expect("stepped match");
            assert!(
                (cur.grid_line, cur.col) > (prev.grid_line, prev.col),
                "step {steps_forward} jumped backwards: prev={prev:?}, cur={cur:?}"
            );
            prev = cur;
            steps_forward += 1;
        }
        assert!(
            steps_forward >= 150,
            "expected monotonic progression across scrollback, got {steps_forward} steps"
        );

        // Scrolling while Find is capped must immediately refresh visible matches (no stale idle state).
        mgr.scroll_active_to_bottom();
        assert!(
            mgr.find.matches.iter().any(|m| m.grid_line >= 0),
            "scroll_active_to_bottom must refresh capped matches for bottom viewport"
        );

        // Scroll far above the initial 200-match window via scroll_active.
        mgr.scroll_active(260);
        let top_vis = -(mgr.active_tab().unwrap().emulator.display_offset() as i32);
        assert!(
            mgr.find
                .matches
                .iter()
                .any(|m| m.grid_line >= top_vis && m.grid_line < top_vis + 24),
            "scroll_active must refresh capped matches for newly visible viewport rows"
        );

        // Wheel scroll back down refreshes immediately too.
        assert!(mgr.handle_wheel(-100.0, 40.0, 40.0));
        let wheel_vis = -(mgr.active_tab().unwrap().emulator.display_offset() as i32);
        assert!(
            mgr.find
                .matches
                .iter()
                .any(|m| m.grid_line >= wheel_vis && m.grid_line < wheel_vis + 24),
            "handle_wheel must refresh capped matches for newly visible viewport rows"
        );

        // Shift+PageUp (ScrollPage) refreshes immediately too.
        let mut shift = Mods::NONE;
        shift.shift = true;
        let page_up = KeyEvent {
            key: Key::PageUp,
            mods: shift,
        };
        assert!(mgr.send_key(&page_up));
        let pg_vis = -(mgr.active_tab().unwrap().emulator.display_offset() as i32);
        assert!(
            mgr.find
                .matches
                .iter()
                .any(|m| m.grid_line >= pg_vis && m.grid_line < pg_vis + 24),
            "ScrollPage must refresh capped matches for newly visible viewport rows"
        );

        // Direct emulator scroll without interaction wrapper is caught by poll() returning changed=true.
        mgr.active_tab_mut().unwrap().emulator.scroll_lines(-50);
        assert!(
            mgr.poll(),
            "poll() must return changed=true when capped find refreshes after scroll"
        );
    }

    #[test]
    fn record_user_key_bytes_tracks_dirty_drafts_and_ignores_scroll_keys() {
        let mut mgr = TerminalManager::new(None);
        mgr.seed_demo_tab("claude", b"ready\r\n");
        let tab = mgr.active_tab_mut().unwrap();

        record_user_key_bytes(tab, b"\x1b[5~");
        record_user_key_bytes(tab, b"\x1b[6~");
        assert!(tab.last_user_input_at.is_none());
        assert!(!tab.user_input_dirty);

        record_user_key_bytes(tab, b"a");
        assert!(tab.last_user_input_at.is_some());
        assert!(tab.user_input_dirty);

        let before_arrow = tab.last_user_input_at.unwrap();
        record_user_key_bytes(tab, b"\x1b[D");
        assert!(tab.last_user_input_at.unwrap() >= before_arrow);
        assert!(tab.user_input_dirty);

        record_user_key_bytes(tab, b"\r");
        assert!(!tab.user_input_dirty);

        record_user_key_bytes(tab, b"\x1b[13;2u");
        assert!(tab.user_input_dirty);
        record_user_key_bytes(tab, b"\x15");
        assert!(!tab.user_input_dirty);

        record_user_key_bytes(tab, b"\x7f");
        assert!(tab.user_input_dirty);
        record_user_key_bytes(tab, b"\x03");
        assert!(!tab.user_input_dirty);

        record_user_key_bytes(tab, b"\x1b[3~");
        assert!(tab.user_input_dirty);
        record_user_key_bytes(tab, b"\n");
        assert!(!tab.user_input_dirty);

        // Ctrl+L updates quiet-grace timestamp without falsely marking a draft dirty.
        record_user_key_bytes(tab, b"\x0c");
        assert!(tab.last_user_input_at.is_some());
        assert!(!tab.user_input_dirty);
    }

    #[cfg(unix)]
    #[test]
    fn send_paste_to_tab_and_write_bytes_to_tab_target_background_tab() {
        let out0 = std::env::temp_dir().join(format!("selt-bg-paste-0-{}.bin", std::process::id()));
        let out1 = std::env::temp_dir().join(format!("selt-bg-paste-1-{}.bin", std::process::id()));
        let _ = std::fs::remove_file(&out0);
        let _ = std::fs::remove_file(&out1);

        let mut mgr = TerminalManager::new(None);
        let script0 = format!(
            "stty raw -echo; printf 'READY0\\n'; exec cat > '{}'",
            out0.display()
        );
        let script1 = format!(
            "stty raw -echo; printf 'READY1\\n'; exec cat > '{}'",
            out1.display()
        );
        let t0 = mgr
            .spawn_command_with_env(
                "bg".into(),
                "/bin/sh".into(),
                vec!["-c".into(), script0],
                std::env::temp_dir(),
                Vec::new(),
            )
            .unwrap();
        let _t1 = mgr
            .spawn_command_with_env(
                "fg".into(),
                "/bin/sh".into(),
                vec!["-c".into(), script1],
                std::env::temp_dir(),
                Vec::new(),
            )
            .unwrap();
        assert_eq!(mgr.active, Some(1));

        let deadline = Instant::now() + std::time::Duration::from_secs(5);
        while Instant::now() < deadline {
            mgr.poll();
            let r0 = !mgr.tabs[0]
                .emulator
                .search_visible_and_scrollback("READY0")
                .is_empty();
            let r1 = !mgr.tabs[1]
                .emulator
                .search_visible_and_scrollback("READY1")
                .is_empty();
            if r0 && r1 {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(15));
        }

        mgr.tabs[0].emulator.feed_bytes(b"\x1b[?2004h");
        assert!(mgr.send_paste_to_tab(&t0, "hello\nworld"));
        assert!(mgr.write_bytes_to_tab(&t0, b"\r"));
        assert!(!mgr.tabs[0].user_input_dirty);
        assert!(mgr.tabs[0].last_user_input_at.is_none());
        assert!(!mgr.tabs[1].user_input_dirty);
        assert!(mgr.tabs[1].last_user_input_at.is_none());

        let expected = b"\x1b[200~hello\nworld\x1b[201~\r";
        let wait_deadline = Instant::now() + std::time::Duration::from_secs(5);
        let mut got0 = Vec::new();
        while Instant::now() < wait_deadline {
            got0 = std::fs::read(&out0).unwrap_or_default();
            if got0.len() >= expected.len() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(15));
        }
        let got1 = std::fs::read(&out1).unwrap_or_default();

        // Terminate child cat processes cleanly via closing tabs.
        mgr.close_tab(1);
        mgr.close_tab(0);
        let _ = std::fs::remove_file(&out0);
        let _ = std::fs::remove_file(&out1);

        assert_eq!(got0, expected);
        assert!(got1.is_empty());
    }
}
