//! Keyboard, mouse, wheel, selection, link, find, and agent-control handlers for `TerminalManager`.

use std::time::Instant;

use alacritty_terminal::term::TermMode;
use rune::{Ime, KeyEvent, Phase};

use crate::input::{
    KeyEncodeResult, KeyboardEncodeContext, encode_key_event, encode_paste, encode_sgr_mouse,
};
use crate::links::TerminalLinkTarget;
use crate::state::{DEFAULT_CELL_WIDTH, DEFAULT_LINE_HEIGHT, TerminalManager, TerminalTabKind};

const WHEEL_IDLE_RESET_MS: u128 = 150;

impl TerminalManager {
    pub fn send_key(&mut self, event: &KeyEvent) -> bool {
        let Some(tab) = self.active_tab_mut() else {
            return false;
        };
        let ctx = KeyboardEncodeContext {
            mode: tab.emulator.mode_flags(),
            modifier_reporting: tab.emulator.modifier_reporting(),
            app_cursor: tab.emulator.application_cursor(),
            is_core_agent: matches!(tab.kind, TerminalTabKind::Agent { .. }),
        };
        match encode_key_event(event, ctx) {
            KeyEncodeResult::Swallow => true,
            KeyEncodeResult::Bubble => false,
            KeyEncodeResult::ScrollPage(dir) => {
                let page = (tab.rows as i32).saturating_sub(1).max(1);
                tab.emulator.scroll_lines(-dir * page);
                true
            }
            KeyEncodeResult::Bytes(bytes) => {
                if let Some(pty) = tab.pty.as_mut()
                    && pty.write_bytes(&bytes).is_ok()
                {
                    tab.emulator.clear_selection();
                    tab.emulator.scroll_to_bottom();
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
                self.ime_preedit = (!text.is_empty()).then(|| text.clone());
                true
            }
            Ime::Commit(text) => {
                self.ime_preedit = None;
                if text.is_empty() {
                    return true;
                }
                if let Some(tab) = self.active_tab_mut()
                    && let Some(pty) = tab.pty.as_mut()
                    && pty.write_bytes(text.as_bytes()).is_ok()
                {
                    tab.emulator.clear_selection();
                    tab.emulator.scroll_to_bottom();
                }
                true
            }
            Ime::Disabled => {
                self.ime_preedit = None;
                true
            }
            Ime::Enabled | Ime::Select(_) => true,
        }
    }

    pub fn cell_metrics(&self) -> (f32, f32) {
        if self.font_size == 13 {
            (DEFAULT_CELL_WIDTH, DEFAULT_LINE_HEIGHT)
        } else {
            let f = f32::from(self.font_size.clamp(10, 20));
            (f * 0.60, (f * 1.38).round().max(12.0))
        }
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

    pub fn start_selection(&mut self, x: f32, y: f32, clicks: u32) {
        let (row, col, right_half) = self.pixel_to_cell(x, y);
        if let Some(tab) = self.active_tab_mut() {
            tab.emulator.start_selection(row, col, right_half, clicks);
        }
    }

    pub fn update_selection(&mut self, x: f32, y: f32) {
        let (row, col, right_half) = self.pixel_to_cell(x, y);
        if let Some(tab) = self.active_tab_mut() {
            tab.emulator.update_selection(row, col, right_half);
        }
    }

    pub fn clear_selection(&mut self) {
        if let Some(tab) = self.active_tab_mut() {
            tab.emulator.clear_selection();
        }
    }

    pub fn select_all(&mut self) {
        if let Some(tab) = self.active_tab_mut() {
            tab.emulator.select_all();
        }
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
                .refresh_if_needed(&tab.id, tab.emulator.generation(), &tab.emulator);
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
    }

    pub fn send_thinking_toggle(&mut self, visible: bool) {
        let seq = if visible {
            b"\x1b[?9001h"
        } else {
            b"\x1b[?9001l"
        };
        if let Some(tab) = self.active_tab_mut()
            && matches!(tab.kind, TerminalTabKind::Agent { .. })
            && let Some(pty) = tab.pty.as_mut()
        {
            let _ = pty.write_bytes(seq);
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

        let Some(tab) = self.active_tab_mut() else {
            return true;
        };
        if matches!(tab.kind, TerminalTabKind::Agent { .. }) {
            let btn = if steps > 0 { 64 } else { 65 };
            let seq = format!("\x1b[<{btn};1;1M").repeat(steps.unsigned_abs() as usize);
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
        if let Some(pty) = tab.pty.as_mut() {
            let _ = pty.write_bytes(&bytes);
            tab.emulator.scroll_to_bottom();
        }
    }

    pub fn send_interrupt(&mut self) {
        if let Some(tab) = self.active_tab_mut()
            && let Some(pty) = tab.pty.as_mut()
        {
            let _ = pty.send_interrupt();
        }
    }

    pub fn scroll_active(&mut self, delta_lines: i32) {
        if let Some(tab) = self.active_tab_mut() {
            tab.emulator.scroll_lines(delta_lines);
        }
    }

    pub fn scroll_active_to_bottom(&mut self) {
        if let Some(tab) = self.active_tab_mut() {
            tab.emulator.scroll_to_bottom();
        }
    }
}
