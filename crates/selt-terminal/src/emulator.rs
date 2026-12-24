//! `alacritty_terminal` VTE/grid emulator wrapper and cached Rune `Span` snapshot builder.

use std::cell::{Cell, RefCell};
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use alacritty_terminal::Term;
use alacritty_terminal::event::{Event as AlacrittyEvent, EventListener};
use alacritty_terminal::grid::{Dimensions, Grid, Scroll};
use alacritty_terminal::index::{Column, Line, Point, Side};
use alacritty_terminal::selection::{Selection, SelectionRange, SelectionType};
use alacritty_terminal::term::cell::{Cell as TermCell, Flags};
use alacritty_terminal::term::color::Colors as TermColors;
use alacritty_terminal::term::{ClipboardType, Config, Osc52, TermDamage, TermMode};
use alacritty_terminal::vte::ansi::{
    Color as AnsiColor, CursorShape, NamedColor, Processor, Rgb, Timeout,
};
use rune::{Color, Span, TextDecoration};
use selt_shared::preferences::ThemeId;

use crate::find::SearchMatch;
use crate::input::normalize_copied_terminal_text;
use crate::keyboard_mode::PtyKeyboardModeTracker;
use crate::links::{TerminalLinkTarget, link_at_col, parse_osc8_hyperlink};
use crate::theme::{TerminalTheme, resolve_color_with_overrides, resolve_slot_rgb, terminal_theme};

const SCROLLBACK_HISTORY_LINES: usize = 10_000;
const MAX_LINK_LINE_CELLS: usize = 16_384;
pub const MAX_CLIPBOARD_BYTES: usize = 4 * 1024 * 1024;
const MAX_OSC_RAW_BYTES: usize = 6 * 1024 * 1024;
const SYNC_UPDATE_SAFETY_TIMEOUT: Duration = Duration::from_millis(250);

type ColorQueryCallback = Arc<dyn Fn(Rgb) -> String + Sync + Send>;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EmulatorEvent {
    Title(String),
    PtyWrite(String),
    ClipboardStore(String),
    Bell,
    Exit,
}

#[derive(Clone, Default)]
pub struct EventProxy {
    events: Arc<Mutex<Vec<EmulatorEvent>>>,
    color_requests: Arc<Mutex<Vec<(usize, ColorQueryCallback)>>>,
}

impl EventProxy {
    pub fn drain(&self) -> Vec<EmulatorEvent> {
        let Ok(mut guard) = self.events.lock() else {
            return Vec::new();
        };
        std::mem::take(&mut *guard)
    }

    fn drain_color_requests(&self) -> Vec<(usize, ColorQueryCallback)> {
        let Ok(mut guard) = self.color_requests.lock() else {
            return Vec::new();
        };
        std::mem::take(&mut *guard)
    }
}

impl EventListener for EventProxy {
    fn send_event(&self, event: AlacrittyEvent) {
        if let AlacrittyEvent::ColorRequest(index, formatter) = event {
            if let Ok(mut guard) = self.color_requests.lock() {
                guard.push((index, formatter));
            }
            return;
        }
        let mapped = match event {
            AlacrittyEvent::Title(title) => Some(EmulatorEvent::Title(title)),
            AlacrittyEvent::ResetTitle => Some(EmulatorEvent::Title(String::new())),
            AlacrittyEvent::PtyWrite(bytes) => Some(EmulatorEvent::PtyWrite(bytes)),
            AlacrittyEvent::ClipboardStore(ClipboardType::Clipboard, text)
                if !text.is_empty() && text.len() <= MAX_CLIPBOARD_BYTES =>
            {
                Some(EmulatorEvent::ClipboardStore(text))
            }
            AlacrittyEvent::Bell => Some(EmulatorEvent::Bell),
            AlacrittyEvent::Exit | AlacrittyEvent::ChildExit(_) => Some(EmulatorEvent::Exit),
            _ => None,
        };
        if let Some(ev) = mapped
            && let Ok(mut guard) = self.events.lock()
        {
            guard.push(ev);
        }
    }
}

/// Timeout state for DEC Mode 2026 (`\x1b[?2026h` / `\x1b[?2026l`) synchronized updates.
#[derive(Default)]
struct SyncUpdateTimer {
    deadline: Cell<Option<Instant>>,
}

impl SyncUpdateTimer {
    fn deadline(&self) -> Option<Instant> {
        self.deadline.get()
    }

    fn is_expired(&self, now: Instant) -> bool {
        self.deadline.get().is_some_and(|d| now >= d)
    }

    #[cfg(test)]
    fn force_expire(&self) {
        if self.deadline.get().is_some() {
            self.deadline
                .set(Some(Instant::now() - Duration::from_millis(1)));
        }
    }
}

impl Timeout for SyncUpdateTimer {
    fn set_timeout(&mut self, _duration: Duration) {
        self.deadline
            .set(Some(Instant::now() + SYNC_UPDATE_SAFETY_TIMEOUT));
    }

    fn clear_timeout(&mut self) {
        self.deadline.set(None);
    }

    fn pending_timeout(&self) -> bool {
        self.deadline.get().is_some()
    }
}

#[derive(Clone, Copy)]
struct GridSize {
    cols: usize,
    rows: usize,
}

impl Dimensions for GridSize {
    fn total_lines(&self) -> usize {
        self.rows
    }

    fn screen_lines(&self) -> usize {
        self.rows
    }

    fn columns(&self) -> usize {
        self.cols
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct RenderedLine {
    pub text: Rc<str>,
    pub spans: Rc<[Span]>,
    pub bg_runs: Rc<[(usize, usize, Color)]>,
    pub strikes: Rc<[(usize, usize, Option<Color>)]>,
    pub decorations: Rc<[TextDecoration]>,
    pub content_hash: u64,
    pub(crate) trim_col: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RenderedCursor {
    pub row: usize,
    pub col: usize,
    pub byte_offset: usize,
    pub trailing_cols: usize,
    pub shape: CursorShape,
    pub wide: bool,
    pub cell_char: Option<char>,
}

#[derive(Clone, Debug)]
pub struct TerminalSnapshot {
    pub cols: usize,
    pub rows: usize,
    pub lines: Vec<RenderedLine>,
    pub cursor: Option<RenderedCursor>,
    pub display_offset: usize,
    pub history_size: usize,
    pub bg_override: Option<Color>,
    pub fg_override: Option<Color>,
    pub cursor_override: Option<Color>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct SnapshotCacheKey {
    generation: u64,
    theme_id: ThemeId,
    is_core_agent: bool,
    highlights_hash: u64,
}

struct SnapshotCacheEntry {
    key: SnapshotCacheKey,
    snapshot: Arc<TerminalSnapshot>,
    had_selection: bool,
    row_hl_hashes: Vec<u64>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum OscGuardState {
    #[default]
    Ground,
    SawEsc,
    InOsc {
        bytes: usize,
        saw_esc: bool,
    },
    DroppingOsc {
        saw_esc: bool,
    },
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum UnderlineKind {
    None,
    Single,
    Double,
    Curly,
    Dotted,
    Dashed,
}

#[derive(Clone, Copy, PartialEq)]
struct CellStyle {
    fg: Color,
    bg: Option<Color>,
    bold: bool,
    italic: bool,
    ul_kind: UnderlineKind,
    ul_color: Option<Color>,
    strikeout: bool,
}

pub struct TerminalEmulator {
    term: Term<EventProxy>,
    processor: Processor<SyncUpdateTimer>,
    proxy: EventProxy,
    keyboard_mode: PtyKeyboardModeTracker,
    osc_guard: OscGuardState,
    cols: usize,
    rows: usize,
    generation: u64,
    content_revision: u64,
    theme_id: Cell<ThemeId>,
    is_core_agent: Cell<bool>,
    dirty_rows: RefCell<Vec<bool>>,
    full_damage: Cell<bool>,
    cached_snapshot: RefCell<Option<SnapshotCacheEntry>>,
}

impl TerminalEmulator {
    pub fn new(cols: usize, rows: usize) -> Self {
        Self::new_with_osc52(cols, rows, true)
    }

    pub fn new_with_osc52(cols: usize, rows: usize, allow_osc52: bool) -> Self {
        let cols = cols.max(2);
        let rows = rows.max(1);
        let proxy = EventProxy::default();
        let config = Config {
            scrolling_history: SCROLLBACK_HISTORY_LINES,
            osc52: if allow_osc52 {
                Osc52::OnlyCopy
            } else {
                Osc52::Disabled
            },
            ..Config::default()
        };
        let term = Term::new(config, &GridSize { cols, rows }, proxy.clone());
        Self {
            term,
            processor: Processor::new(),
            proxy,
            keyboard_mode: PtyKeyboardModeTracker::default(),
            osc_guard: OscGuardState::Ground,
            cols,
            rows,
            generation: 0,
            content_revision: 0,
            theme_id: Cell::new(ThemeId::Dark),
            is_core_agent: Cell::new(allow_osc52),
            dirty_rows: RefCell::new(vec![true; rows]),
            full_damage: Cell::new(true),
            cached_snapshot: RefCell::new(None),
        }
    }

    fn bump_gen(&mut self) {
        self.generation = self.generation.wrapping_add(1);
    }

    fn bump_content(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        self.content_revision = self.content_revision.wrapping_add(1);
    }

    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// Monotonic counter incremented only when terminal cell content or dimensions change
    /// (not on viewport scroll or selection changes).
    pub fn content_revision(&self) -> u64 {
        self.content_revision
    }

    pub fn set_theme_context(&self, theme_id: ThemeId, is_core_agent: bool) {
        self.theme_id.set(theme_id);
        self.is_core_agent.set(is_core_agent);
    }

    pub fn modifier_reporting(&self) -> bool {
        self.keyboard_mode.modifier_reporting()
    }

    pub fn application_cursor(&self) -> bool {
        self.keyboard_mode.application_cursor()
    }

    /// Returns true while DEC Mode 2026 (`\x1b[?2026h`) synchronized output buffering is active.
    pub fn is_sync_active(&self) -> bool {
        self.processor.sync_timeout().pending_timeout()
    }

    /// Returns the safety deadline for an active DEC Mode 2026 synchronized update, if any.
    pub fn sync_deadline(&self) -> Option<Instant> {
        self.processor.sync_timeout().deadline()
    }

    /// Flushes a buffered DEC Mode 2026 synchronized update if its safety timeout has elapsed.
    pub fn flush_expired_sync(&mut self) -> bool {
        if self.processor.sync_timeout().is_expired(Instant::now()) {
            return self.stop_sync();
        }
        false
    }

    /// Immediately ends any active DEC Mode 2026 synchronized update and applies buffered bytes.
    pub fn stop_sync(&mut self) -> bool {
        if !self.is_sync_active() {
            return false;
        }
        self.processor.stop_sync(&mut self.term);
        self.record_term_damage();
        self.bump_content();
        true
    }

    fn record_term_damage(&mut self) {
        if self.display_offset() != 0 || self.full_damage.get() {
            // Sync `Term`'s internal `last_cursor` before resetting damage so the next
            // partial update does not spuriously damage a stale cursor row.
            let _ = self.term.damage();
            self.term.reset_damage();
            self.full_damage.set(true);
            return;
        }
        let rows = self.rows;
        match self.term.damage() {
            TermDamage::Full => {
                self.full_damage.set(true);
            }
            TermDamage::Partial(iter) => {
                let mut dirty = self.dirty_rows.borrow_mut();
                if dirty.len() != rows {
                    self.full_damage.set(true);
                } else {
                    for bounds in iter {
                        if bounds.line < rows {
                            dirty[bounds.line] = true;
                        }
                    }
                }
            }
        }
        self.term.reset_damage();
    }

    pub fn feed_bytes(&mut self, bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }
        self.flush_expired_sync();
        let was_sync = self.is_sync_active();
        let prev_sync_bytes = self.processor.sync_bytes_count();

        self.keyboard_mode.feed(bytes);
        // Guard against unbounded `vte` OSC buffer allocation (OOM DoS) by aborting any
        // OSC stream exceeding `MAX_OSC_RAW_BYTES` with `CAN` (0x18).
        let mut chunk_start = 0usize;
        let mut i = 0usize;
        while i < bytes.len() {
            let b = bytes[i];
            match self.osc_guard {
                OscGuardState::Ground => {
                    if b == 0x1b {
                        self.osc_guard = OscGuardState::SawEsc;
                    }
                    i += 1;
                }
                OscGuardState::SawEsc => {
                    if b == b']' {
                        self.osc_guard = OscGuardState::InOsc {
                            bytes: 0,
                            saw_esc: false,
                        };
                    } else if b != 0x1b {
                        self.osc_guard = OscGuardState::Ground;
                    }
                    i += 1;
                }
                OscGuardState::InOsc {
                    bytes: osc_len,
                    saw_esc,
                } => {
                    if b == 0x07 || b == 0x18 || b == 0x1a || (saw_esc && b == b'\\') {
                        self.osc_guard = OscGuardState::Ground;
                    } else if osc_len + 1 > MAX_OSC_RAW_BYTES {
                        if chunk_start < i {
                            self.processor
                                .advance(&mut self.term, &bytes[chunk_start..i]);
                        }
                        self.processor.advance(&mut self.term, &[0x18]);
                        self.osc_guard = OscGuardState::DroppingOsc { saw_esc: b == 0x1b };
                        chunk_start = i + 1;
                    } else {
                        self.osc_guard = OscGuardState::InOsc {
                            bytes: osc_len + 1,
                            saw_esc: b == 0x1b,
                        };
                    }
                    i += 1;
                }
                OscGuardState::DroppingOsc { saw_esc } => {
                    if b == 0x07 || b == 0x18 || b == 0x1a || (saw_esc && b == b'\\') {
                        self.osc_guard = OscGuardState::Ground;
                    } else {
                        self.osc_guard = OscGuardState::DroppingOsc { saw_esc: b == 0x1b };
                    }
                    i += 1;
                    chunk_start = i;
                }
            }
        }
        if chunk_start < bytes.len() {
            self.processor
                .advance(&mut self.term, &bytes[chunk_start..]);
        }

        let now_sync = self.is_sync_active();
        let next_sync_bytes = self.processor.sync_bytes_count();
        let purely_buffered_continuing =
            was_sync && now_sync && next_sync_bytes == prev_sync_bytes + bytes.len();
        let purely_buffered_entering = !was_sync
            && now_sync
            && bytes.starts_with(b"\x1b[?2026h")
            && next_sync_bytes == bytes.len().saturating_sub(8);
        if purely_buffered_continuing || purely_buffered_entering {
            return;
        }

        self.record_term_damage();
        self.bump_content();
    }

    pub fn resize(&mut self, cols: usize, rows: usize) {
        let cols = cols.max(2);
        let rows = rows.max(1);
        if cols == self.cols && rows == self.rows {
            return;
        }
        self.cols = cols;
        self.rows = rows;
        self.term.resize(GridSize { cols, rows });
        let _ = self.term.damage();
        self.term.reset_damage();
        *self.dirty_rows.borrow_mut() = vec![true; rows];
        self.full_damage.set(true);
        self.bump_content();
    }

    pub fn scroll_lines(&mut self, delta: i32) {
        if delta != 0 {
            self.term.scroll_display(Scroll::Delta(delta));
            self.full_damage.set(true);
            self.bump_gen();
        }
    }

    pub fn scroll_to_bottom(&mut self) {
        if self.display_offset() != 0 {
            self.term.scroll_display(Scroll::Bottom);
            self.full_damage.set(true);
            self.bump_gen();
        }
    }

    pub fn scroll_to_grid_line(&mut self, grid_line: i32) {
        let history = self.term.grid().history_size() as i32;
        let desired_top = grid_line - (self.rows as i32 / 2);
        let desired_offset = (-desired_top).clamp(0, history);
        let delta = desired_offset - self.display_offset() as i32;
        self.scroll_lines(delta);
    }

    pub fn display_offset(&self) -> usize {
        self.term.grid().display_offset()
    }

    pub fn history_size(&self) -> usize {
        self.term.grid().history_size()
    }

    pub fn mode_flags(&self) -> TermMode {
        *self.term.mode()
    }

    pub fn bracketed_paste_enabled(&self) -> bool {
        self.mode_flags().contains(TermMode::BRACKETED_PASTE)
    }

    pub fn cols(&self) -> usize {
        self.cols
    }

    pub fn rows(&self) -> usize {
        self.rows
    }

    pub fn drain_events(&self) -> Vec<EmulatorEvent> {
        let mut events = self.proxy.drain();
        let color_requests = self.proxy.drain_color_requests();
        if !color_requests.is_empty() {
            let theme = terminal_theme(self.theme_id.get(), self.is_core_agent.get());
            let overrides = self.term.colors();
            for (index, formatter) in color_requests {
                let rgb = resolve_slot_rgb(index, &theme, overrides);
                events.push(EmulatorEvent::PtyWrite(formatter(rgb)));
            }
        }
        events
    }

    fn viewport_point(&self, row: usize, col: usize) -> Point {
        let clamped_row = row.min(self.rows.saturating_sub(1)) as i32;
        let clamped_col = col.min(self.cols.saturating_sub(1));
        let offset = self.display_offset() as i32;
        Point::new(Line(clamped_row - offset), Column(clamped_col))
    }

    pub fn start_selection(&mut self, row: usize, col: usize, right_half: bool, clicks: u32) {
        let point = self.viewport_point(row, col);
        let side = if right_half { Side::Right } else { Side::Left };
        let ty = match clicks {
            2 => SelectionType::Semantic,
            3.. => SelectionType::Lines,
            _ => SelectionType::Simple,
        };
        self.term.selection = Some(Selection::new(ty, point, side));
        self.full_damage.set(true);
        self.bump_gen();
    }

    pub fn update_selection(&mut self, row: usize, col: usize, right_half: bool) {
        let point = self.viewport_point(row, col);
        let side = if right_half { Side::Right } else { Side::Left };
        if let Some(sel) = &mut self.term.selection {
            sel.update(point, side);
            self.full_damage.set(true);
            self.bump_gen();
        }
    }

    pub fn clear_selection(&mut self) {
        if self.term.selection.is_some() {
            self.term.selection = None;
            self.full_damage.set(true);
            self.bump_gen();
        }
    }

    pub fn select_all(&mut self) {
        let top = self.term.grid().topmost_line();
        let bottom = self.term.grid().bottommost_line();
        let last_col = self.term.grid().last_column();
        let mut sel = Selection::new(SelectionType::Lines, Point::new(top, Column(0)), Side::Left);
        sel.update(Point::new(bottom, last_col), Side::Right);
        sel.include_all();
        self.term.selection = Some(sel);
        self.full_damage.set(true);
        self.bump_gen();
    }

    /// O(1) check whether a non-empty terminal selection currently exists without materializing text.
    pub fn has_selection(&self) -> bool {
        self.term.selection.as_ref().is_some_and(|s| !s.is_empty())
    }

    pub fn selected_text(&self) -> Option<String> {
        self.term
            .selection_to_string()
            .map(|s| {
                normalize_copied_terminal_text(&s)
                    .trim_end_matches('\n')
                    .to_string()
            })
            .filter(|s| !s.is_empty())
    }

    pub fn clear_screen(&mut self) {
        self.clear_selection();
        self.feed_bytes(b"\x1b[2J\x1b[3J\x1b[H");
    }

    /// Resolves OSC 8 hyperlinks first, then scans soft-wrapped logical lines (`Flags::WRAPLINE`)
    /// so URLs and file paths spanning multiple rows remain clickable.
    pub fn link_at_viewport_cell(&self, row: usize, col: usize) -> Option<TerminalLinkTarget> {
        if row >= self.rows || col >= self.cols || self.cols == 0 {
            return None;
        }
        let grid = self.term.grid();
        let display_offset = grid.display_offset() as i32;
        let target_line = row as i32 - display_offset;
        let top_limit = -(grid.history_size() as i32);
        let bottom_limit = self.rows as i32 - 1;
        if target_line < top_limit || target_line > bottom_limit {
            return None;
        }

        let cell = &grid[Line(target_line)][Column(col)];
        if let Some(hl) = cell.hyperlink()
            && let Some(target) = parse_osc8_hyperlink(hl.uri())
        {
            return Some(target);
        }

        let max_extra_lines = (MAX_LINK_LINE_CELLS / self.cols.max(1)).max(1) as i32;
        let mut start_line = target_line;
        while start_line > top_limit && (target_line - start_line) < max_extra_lines {
            let prev = Line(start_line - 1);
            let last_cell = &grid[prev][Column(self.cols - 1)];
            if last_cell.flags.contains(Flags::WRAPLINE) {
                start_line -= 1;
            } else {
                break;
            }
        }

        let mut end_line = target_line;
        while end_line < bottom_limit && (end_line - start_line) < max_extra_lines {
            let cur_last = &grid[Line(end_line)][Column(self.cols - 1)];
            if cur_last.flags.contains(Flags::WRAPLINE) {
                end_line += 1;
            } else {
                break;
            }
        }

        let mut joined = String::with_capacity(((end_line - start_line + 1) as usize) * self.cols);
        let mut target_char_col = None;
        for line_i in start_line..=end_line {
            let row_cells = &grid[Line(line_i)];
            for c in 0..self.cols {
                if line_i == target_line && c == col {
                    target_char_col = Some(joined.chars().count());
                }
                let cell = &row_cells[Column(c)];
                if cell
                    .flags
                    .intersects(Flags::WIDE_CHAR_SPACER | Flags::LEADING_WIDE_CHAR_SPACER)
                {
                    continue;
                }
                joined.push(if cell.c == '\0' { ' ' } else { cell.c });
            }
        }
        let trimmed = joined.trim_end();
        let char_col = target_char_col?;
        if char_col >= trimmed.chars().count() {
            return None;
        }
        link_at_col(trimmed, char_col)
    }

    pub fn snapshot(
        &self,
        theme: &TerminalTheme,
        highlights: Option<(&[SearchMatch], usize)>,
    ) -> Arc<TerminalSnapshot> {
        self.theme_id.set(theme.theme_id);
        self.is_core_agent.set(theme.is_core_agent);

        let mut hasher = DefaultHasher::new();
        if let Some((matches, active_idx)) = highlights {
            matches.len().hash(&mut hasher);
            active_idx.hash(&mut hasher);
            for m in matches {
                m.grid_line.hash(&mut hasher);
                m.col.hash(&mut hasher);
                m.len_cols.hash(&mut hasher);
            }
        }
        let key = SnapshotCacheKey {
            generation: self.generation,
            theme_id: theme.theme_id,
            is_core_agent: theme.is_core_agent,
            highlights_hash: hasher.finish(),
        };
        if let Some(entry) = &*self.cached_snapshot.borrow()
            && entry.key == key
        {
            return Arc::clone(&entry.snapshot);
        }

        let (built, had_selection, row_hl_hashes) = self.build_snapshot(theme, highlights);
        // Preserves the public `Arc<TerminalSnapshot>` return type while rows hold UI-thread
        // `Rc<str>` / `Rc<[Span]>` buffers for zero-copy Rune `text()` and `spans_shared()`.
        #[allow(clippy::arc_with_non_send_sync)]
        let built = Arc::new(built);
        *self.cached_snapshot.borrow_mut() = Some(SnapshotCacheEntry {
            key,
            snapshot: Arc::clone(&built),
            had_selection,
            row_hl_hashes,
        });
        built
    }

    fn build_snapshot(
        &self,
        theme: &TerminalTheme,
        highlights: Option<(&[SearchMatch], usize)>,
    ) -> (TerminalSnapshot, bool, Vec<u64>) {
        let content = self.term.renderable_content();
        let grid = self.term.grid();
        let colors = self.term.colors();
        let rows = self.rows;
        let cols = self.cols;
        let display_offset = content.display_offset;
        let history_size = grid.history_size();
        let selection = content.selection;
        let has_selection = selection.is_some();

        let fg_override = colors[NamedColor::Foreground].map(|c| Color::srgb_u8(c.r, c.g, c.b));
        let bg_override = colors[NamedColor::Background].map(|c| Color::srgb_u8(c.r, c.g, c.b));
        let cursor_override = colors[NamedColor::Cursor].map(|c| Color::srgb_u8(c.r, c.g, c.b));
        let effective_fg = fg_override.unwrap_or(theme.fg);
        let effective_bg = bg_override.unwrap_or(theme.bg);

        // Index find highlights by visible viewport row in a single O(M) pass.
        let mut row_highlights: Vec<Vec<(usize, usize, bool)>> = vec![Vec::new(); rows];
        let mut row_hl_hashes: Vec<u64> = vec![0; rows];
        if let Some((matches, active_idx)) = highlights {
            for (i, m) in matches.iter().enumerate() {
                let row_i = m.grid_line + display_offset as i32;
                if row_i >= 0 && row_i < rows as i32 {
                    let r = row_i as usize;
                    row_highlights[r].push((m.col, m.col + m.len_cols, i == active_idx));
                }
            }
            for (r, hl) in row_highlights.iter().enumerate() {
                if !hl.is_empty() {
                    let mut h = DefaultHasher::new();
                    hl.hash(&mut h);
                    row_hl_hashes[r] = h.finish();
                }
            }
        }

        let prev_cache = self.cached_snapshot.borrow();
        let full_damage = self.full_damage.get();
        let can_reuse_rows = !full_damage
            && !has_selection
            && prev_cache.as_ref().is_some_and(|prev| {
                !prev.had_selection
                    && prev.key.theme_id == theme.theme_id
                    && prev.key.is_core_agent == theme.is_core_agent
                    && prev.snapshot.cols == cols
                    && prev.snapshot.rows == rows
                    && prev.snapshot.display_offset == display_offset
                    && prev.snapshot.bg_override == bg_override
                    && prev.snapshot.fg_override == fg_override
                    && prev.row_hl_hashes.len() == rows
            });

        let mut dirty = self.dirty_rows.borrow_mut();
        if dirty.len() != rows {
            dirty.resize(rows, true);
        }

        let mut lines = Vec::with_capacity(rows);
        for r in 0..rows {
            if can_reuse_rows
                && !dirty[r]
                && let Some(prev) = prev_cache.as_ref()
                && prev.row_hl_hashes[r] == row_hl_hashes[r]
            {
                lines.push(prev.snapshot.lines[r].clone());
                continue;
            }
            let line = build_rendered_row(
                grid,
                r,
                display_offset,
                cols,
                theme,
                colors,
                effective_fg,
                effective_bg,
                selection,
                &row_highlights[r],
            );
            lines.push(line);
        }
        drop(prev_cache);

        dirty.fill(false);
        self.full_damage.set(false);

        let cursor_line = content.cursor.point.line.0 + display_offset as i32;
        let raw_cursor_col = content.cursor.point.column.0.min(cols.saturating_sub(1));
        let cursor = if display_offset == 0
            && content.cursor.shape != CursorShape::Hidden
            && cursor_line >= 0
            && cursor_line < rows as i32
        {
            let r = cursor_line as usize;
            let row_cells = &grid[Line(r as i32)];
            let cursor_col = if raw_cursor_col > 0
                && row_cells[Column(raw_cursor_col)]
                    .flags
                    .contains(Flags::WIDE_CHAR_SPACER)
            {
                raw_cursor_col - 1
            } else {
                raw_cursor_col
            };
            let mut cursor_byte_offset = 0usize;
            let mut cursor_prefix_col = 0usize;
            for c in 0..cursor_col.min(cols) {
                let cell = &row_cells[Column(c)];
                if cell
                    .flags
                    .intersects(Flags::WIDE_CHAR_SPACER | Flags::LEADING_WIDE_CHAR_SPACER)
                {
                    continue;
                }
                let ch = if cell.c == '\0' { ' ' } else { cell.c };
                cursor_byte_offset += ch.len_utf8();
                if let Some(extra) = cell.zerowidth() {
                    for zc in extra {
                        cursor_byte_offset += zc.len_utf8();
                    }
                }
                cursor_prefix_col = if cell.flags.contains(Flags::WIDE_CHAR) {
                    c + 2
                } else {
                    c + 1
                };
            }
            let trim_len = lines[r].text.len();
            let trim_col = lines[r].trim_col;
            let (byte_offset, trailing_cols) = if cursor_byte_offset <= trim_len {
                (
                    cursor_byte_offset,
                    cursor_col.saturating_sub(cursor_prefix_col),
                )
            } else {
                (trim_len, cursor_col.saturating_sub(trim_col))
            };
            let cursor_cell = &row_cells[Column(cursor_col)];
            let wide = cursor_cell.flags.contains(Flags::WIDE_CHAR) && cursor_col + 1 < cols;
            let cell_char = (!cursor_cell.flags.contains(Flags::HIDDEN)
                && cursor_cell.c != '\0'
                && cursor_cell.c != ' ')
                .then_some(cursor_cell.c);
            Some(RenderedCursor {
                row: r,
                col: cursor_col,
                byte_offset,
                trailing_cols,
                shape: content.cursor.shape,
                wide,
                cell_char,
            })
        } else {
            None
        };

        (
            TerminalSnapshot {
                cols,
                rows,
                lines,
                cursor,
                display_offset,
                history_size,
                bg_override,
                fg_override,
                cursor_override,
            },
            has_selection,
            row_hl_hashes,
        )
    }

    pub fn search_all(&self, query: &str, max_matches: usize) -> (Vec<SearchMatch>, bool) {
        let q = query.trim().to_lowercase();
        if q.is_empty() || max_matches == 0 {
            return (Vec::new(), false);
        }
        let grid = self.term.grid();
        let top = -(grid.history_size() as i32);
        let bottom = grid.screen_lines() as i32;
        let display_offset = grid.display_offset() as i32;
        let vis_top = (-display_offset).clamp(top, bottom);
        let vis_bottom = (bottom - display_offset).clamp(top, bottom);

        let mut matches = Vec::new();
        let mut capped = false;
        let q_chars = q.chars().count();

        // 1. Scan visible viewport rows first so on-screen matches are never hidden by the cap.
        for line_i in vis_top..vis_bottom {
            scan_line_matches(
                grid,
                self.cols,
                line_i,
                &q,
                q_chars,
                max_matches,
                &mut matches,
                &mut capped,
            );
            if capped {
                break;
            }
        }
        // 2. Scan newer lines below the viewport (when scrolled up).
        if !capped {
            for line_i in vis_bottom..bottom {
                scan_line_matches(
                    grid,
                    self.cols,
                    line_i,
                    &q,
                    q_chars,
                    max_matches,
                    &mut matches,
                    &mut capped,
                );
                if capped {
                    break;
                }
            }
        }
        // 3. Scan older scrollback above the viewport, closest lines first.
        if !capped {
            for line_i in (top..vis_top).rev() {
                scan_line_matches(
                    grid,
                    self.cols,
                    line_i,
                    &q,
                    q_chars,
                    max_matches,
                    &mut matches,
                    &mut capped,
                );
                if capped {
                    break;
                }
            }
        }

        // Keep chronological top-to-bottom order for predictable Next/Prev stepping.
        matches.sort_unstable_by_key(|m| (m.grid_line, m.col));
        (matches, capped)
    }

    pub fn search_visible_and_scrollback(&self, query: &str) -> Vec<SearchMatch> {
        self.search_all(query, 200).0
    }

    /// Extract the most recent lines from scrollback and the visible viewport
    /// as plain UTF-8 text (bounded by `max_lines` and `max_chars`), stitching
    /// soft-wrapped rows (`Flags::WRAPLINE`) back into unbroken logical lines,
    /// trimming trailing blank lines, and preserving chronological order.
    pub fn recent_text(&self, max_lines: usize, max_chars: usize) -> String {
        if max_lines == 0 || max_chars == 0 {
            return String::new();
        }
        let grid = self.term.grid();
        let top = -(grid.history_size() as i32);
        let bottom = grid.screen_lines() as i32;
        if bottom <= top {
            return String::new();
        }
        let cols = self.cols;
        let max_phys_rows = max_lines.saturating_mul(8).max(max_lines);
        let mut rev_rows: Vec<(String, bool)> = Vec::new();
        let mut logical_lines = 0usize;
        let mut saw_non_blank = false;

        for line_i in (top..bottom).rev() {
            let row_cells = &grid[Line(line_i)];
            let wrapped = cols > 0 && row_cells[Column(cols - 1)].flags.contains(Flags::WRAPLINE);
            let mut row = String::with_capacity(cols);
            for col in 0..cols {
                let cell = &row_cells[Column(col)];
                if cell
                    .flags
                    .intersects(Flags::WIDE_CHAR_SPACER | Flags::LEADING_WIDE_CHAR_SPACER)
                {
                    continue;
                }
                let ch = if cell.c == '\0' { ' ' } else { cell.c };
                row.push(ch);
                if let Some(extra) = cell.zerowidth() {
                    for zc in extra {
                        row.push(*zc);
                    }
                }
            }
            if !wrapped {
                let trimmed_len = row.trim_end().len();
                row.truncate(trimmed_len);
            }
            if !saw_non_blank {
                if row.trim_end().is_empty() && !wrapped {
                    continue;
                }
                saw_non_blank = true;
            }
            if !wrapped {
                logical_lines += 1;
                if logical_lines > max_lines {
                    break;
                }
            }
            rev_rows.push((row, wrapped));
            if rev_rows.len() >= max_phys_rows {
                break;
            }
        }

        rev_rows.reverse();
        let mut logical: Vec<String> = Vec::new();
        let mut current = String::new();
        for (row, wrapped) in rev_rows {
            current.push_str(&row);
            if !wrapped {
                let trimmed_len = current.trim_end().len();
                current.truncate(trimmed_len);
                logical.push(std::mem::take(&mut current));
            }
        }
        if !current.is_empty() {
            let trimmed_len = current.trim_end().len();
            current.truncate(trimmed_len);
            logical.push(current);
        }
        let first_non_empty = logical
            .iter()
            .position(|l| !l.is_empty())
            .unwrap_or(logical.len());
        let last_non_empty = logical
            .iter()
            .rposition(|l| !l.is_empty())
            .map(|i| i + 1)
            .unwrap_or(first_non_empty);
        if first_non_empty >= last_non_empty {
            return String::new();
        }
        let joined = logical[first_non_empty..last_non_empty].join("\n");
        let char_count = joined.chars().count();
        if char_count <= max_chars {
            return joined;
        }
        if max_chars == 1 {
            return "…".to_string();
        }
        let keep = max_chars - 1;
        let skip = char_count - keep;
        let start_byte = joined
            .char_indices()
            .nth(skip)
            .map(|(idx, _)| idx)
            .unwrap_or(joined.len());
        let mut out = String::with_capacity(joined.len() - start_byte + 3);
        out.push('…');
        out.push_str(&joined[start_byte..]);
        out
    }
}

#[allow(clippy::too_many_arguments)]
fn build_rendered_row(
    grid: &Grid<TermCell>,
    row_idx: usize,
    display_offset: usize,
    cols: usize,
    theme: &TerminalTheme,
    colors: &TermColors,
    effective_fg: Color,
    effective_bg: Color,
    selection: Option<SelectionRange>,
    row_hl: &[(usize, usize, bool)],
) -> RenderedLine {
    let grid_line = Line(row_idx as i32 - display_offset as i32);
    let row_cells = &grid[grid_line];

    let mut text_str = String::with_capacity(cols);
    let mut runs: Vec<(usize, usize, CellStyle)> = Vec::new();
    let mut bg_runs: Vec<(usize, usize, Color)> = Vec::new();
    let mut trim_len = 0usize;
    let mut trim_col = 0usize;

    for col in 0..cols {
        let cell = &row_cells[Column(col)];
        if cell
            .flags
            .intersects(Flags::WIDE_CHAR_SPACER | Flags::LEADING_WIDE_CHAR_SPACER)
        {
            continue;
        }
        let point = Point::new(grid_line, Column(col));
        let selected = selection.is_some_and(|sel| sel.contains(point));
        let highlight_kind = if row_hl.is_empty() {
            None
        } else {
            let mut found = None;
            for &(start_c, end_c, is_active) in row_hl {
                if col >= start_c && col < end_c {
                    if is_active {
                        found = Some(true);
                        break;
                    }
                    found = Some(false);
                }
            }
            found
        };

        let mut fg = resolve_color_with_overrides(cell.fg, theme, colors);
        let mut bg = match cell.bg {
            AnsiColor::Named(NamedColor::Background) => None,
            other => Some(resolve_color_with_overrides(other, theme, colors)),
        };

        // Apply DIM before INVERSE so dimmed inverted cells dim the foreground before swapping.
        if cell.flags.contains(Flags::DIM) {
            fg = fg.alpha(0.65);
        }
        if cell.flags.contains(Flags::INVERSE) {
            let prev_fg = fg;
            let prev_bg = bg.unwrap_or(effective_bg);
            fg = prev_bg;
            bg = Some(prev_fg);
        }
        if cell.flags.contains(Flags::HIDDEN) {
            fg = bg.unwrap_or(effective_bg);
        }

        if selected {
            bg = Some(theme.selection_bg);
        }
        match highlight_kind {
            Some(true) => {
                fg = theme.cursor_accent;
                bg = Some(theme.cursor);
            }
            Some(false) if !selected => {
                bg = Some(theme.selection_bg);
            }
            _ => {}
        }

        let bold = cell.flags.contains(Flags::BOLD);
        let italic = cell.flags.contains(Flags::ITALIC);
        let ul_kind = if cell.flags.contains(Flags::UNDERCURL) {
            UnderlineKind::Curly
        } else if cell.flags.contains(Flags::DOUBLE_UNDERLINE) {
            UnderlineKind::Double
        } else if cell.flags.contains(Flags::DOTTED_UNDERLINE) {
            UnderlineKind::Dotted
        } else if cell.flags.contains(Flags::DASHED_UNDERLINE) {
            UnderlineKind::Dashed
        } else if cell.flags.contains(Flags::UNDERLINE) {
            UnderlineKind::Single
        } else {
            UnderlineKind::None
        };
        let ul_color = if ul_kind != UnderlineKind::None {
            Some(
                cell.underline_color()
                    .map(|c| resolve_color_with_overrides(c, theme, colors))
                    .unwrap_or(fg),
            )
        } else {
            None
        };
        let strikeout = cell.flags.contains(Flags::STRIKEOUT);

        let style = CellStyle {
            fg,
            bg,
            bold,
            italic,
            ul_kind,
            ul_color,
            strikeout,
        };

        let start = text_str.len();
        let ch = if cell.c == '\0' { ' ' } else { cell.c };
        text_str.push(ch);
        if let Some(extra) = cell.zerowidth() {
            for zc in extra {
                text_str.push(*zc);
            }
        }
        let end = text_str.len();

        let col_end = if cell.flags.contains(Flags::WIDE_CHAR) {
            col + 2
        } else {
            col + 1
        };

        if let Some(bg_c) = bg {
            if let Some((_, prev_end, prev_c)) = bg_runs.last_mut()
                && *prev_end == col
                && *prev_c == bg_c
            {
                *prev_end = col_end;
            } else {
                bg_runs.push((col, col_end, bg_c));
            }
        }

        let is_non_blank_or_styled =
            ch != ' ' || bg.is_some() || ul_kind != UnderlineKind::None || strikeout;
        if is_non_blank_or_styled {
            trim_len = end;
            trim_col = col_end;
        }

        if let Some((_, prev_end, prev_style)) = runs.last_mut()
            && *prev_end == start
            && *prev_style == style
        {
            *prev_end = end;
        } else {
            runs.push((start, end, style));
        }
    }

    text_str.truncate(trim_len);

    let mut spans = Vec::new();
    let mut strikes = Vec::new();
    let mut decorations = Vec::new();

    for (start, end, st) in runs {
        if start >= trim_len {
            continue;
        }
        let clamped_end = end.min(trim_len);
        if st.strikeout {
            strikes.push((start, clamped_end, Some(st.fg)));
        }
        if let Some(ul_c) = st.ul_color {
            match st.ul_kind {
                UnderlineKind::Double => {
                    decorations.push(
                        TextDecoration::underline(start..clamped_end)
                            .double()
                            .color(ul_c),
                    );
                }
                UnderlineKind::Curly => {
                    decorations.push(
                        TextDecoration::underline(start..clamped_end)
                            .wavy()
                            .color(ul_c),
                    );
                }
                UnderlineKind::Dotted => {
                    decorations.push(
                        TextDecoration::underline(start..clamped_end)
                            .dotted()
                            .color(ul_c),
                    );
                }
                UnderlineKind::Dashed => {
                    decorations.push(
                        TextDecoration::underline(start..clamped_end)
                            .dashed()
                            .color(ul_c),
                    );
                }
                UnderlineKind::Single | UnderlineKind::None => {}
            }
        }

        let single_ul = (st.ul_kind == UnderlineKind::Single)
            .then_some(st.ul_color)
            .flatten();
        let is_default = st.fg == effective_fg && !st.bold && !st.italic && single_ul.is_none();
        if is_default {
            continue;
        }
        let mut span = Span::new(start, clamped_end).color(st.fg);
        if st.bold {
            span = span.bold();
        }
        if st.italic {
            span = span.italic();
        }
        if let Some(ul_c) = single_ul {
            span.underline = Some(ul_c);
        }
        spans.push(span);
    }

    let content_hash = hash_rendered_line(&text_str, &spans, &bg_runs, &strikes, &decorations);

    RenderedLine {
        text: Rc::from(text_str),
        spans: Rc::from(spans),
        bg_runs: Rc::from(bg_runs),
        strikes: Rc::from(strikes),
        decorations: Rc::from(decorations),
        content_hash,
        trim_col,
    }
}

fn hash_color(c: Color, h: &mut DefaultHasher) {
    c.r.to_bits().hash(h);
    c.g.to_bits().hash(h);
    c.b.to_bits().hash(h);
    c.a.to_bits().hash(h);
}

fn hash_rendered_line(
    text: &str,
    spans: &[Span],
    bg_runs: &[(usize, usize, Color)],
    strikes: &[(usize, usize, Option<Color>)],
    decorations: &[TextDecoration],
) -> u64 {
    let mut h = DefaultHasher::new();
    text.hash(&mut h);
    spans.len().hash(&mut h);
    for sp in spans {
        sp.start.hash(&mut h);
        sp.end.hash(&mut h);
        sp.italic.hash(&mut h);
        sp.weight.map(f32::to_bits).hash(&mut h);
        if let Some(c) = sp.color {
            1u8.hash(&mut h);
            hash_color(c, &mut h);
        } else {
            0u8.hash(&mut h);
        }
        if let Some(bg) = sp.bg {
            1u8.hash(&mut h);
            hash_color(bg, &mut h);
        } else {
            0u8.hash(&mut h);
        }
        if let Some(ul) = sp.underline {
            1u8.hash(&mut h);
            hash_color(ul, &mut h);
        } else {
            0u8.hash(&mut h);
        }
    }
    bg_runs.len().hash(&mut h);
    for &(s, e, c) in bg_runs {
        s.hash(&mut h);
        e.hash(&mut h);
        hash_color(c, &mut h);
    }
    strikes.len().hash(&mut h);
    for &(s, e, c) in strikes {
        s.hash(&mut h);
        e.hash(&mut h);
        if let Some(color) = c {
            1u8.hash(&mut h);
            hash_color(color, &mut h);
        } else {
            0u8.hash(&mut h);
        }
    }
    decorations.hash(&mut h);
    h.finish()
}

#[allow(clippy::too_many_arguments)]
fn scan_line_matches(
    grid: &Grid<TermCell>,
    cols: usize,
    line_i: i32,
    q: &str,
    q_chars: usize,
    max_matches: usize,
    matches: &mut Vec<SearchMatch>,
    capped: &mut bool,
) {
    let row_cells = &grid[Line(line_i)];
    let mut lower = String::with_capacity(cols);
    let mut col_map: Vec<(usize, usize)> = Vec::with_capacity(cols);
    let mut last_non_ws_byte = 0usize;
    let mut last_non_ws_map = 0usize;
    for col in 0..cols {
        let cell = &row_cells[Column(col)];
        if cell
            .flags
            .intersects(Flags::WIDE_CHAR_SPACER | Flags::LEADING_WIDE_CHAR_SPACER)
        {
            continue;
        }
        let ch = if cell.c == '\0' { ' ' } else { cell.c };
        let cell_end_col = if cell.flags.contains(Flags::WIDE_CHAR) {
            (col + 2).min(cols)
        } else {
            col + 1
        };
        for lc in ch.to_lowercase() {
            lower.push(lc);
            col_map.push((col, cell_end_col));
            if !lc.is_whitespace() {
                last_non_ws_byte = lower.len();
                last_non_ws_map = col_map.len();
            }
        }
    }
    lower.truncate(last_non_ws_byte);
    col_map.truncate(last_non_ws_map);
    if lower.is_empty() {
        return;
    }
    let mut byte_pos = 0usize;
    while let Some(rel) = lower[byte_pos..].find(q) {
        let abs_byte = byte_pos + rel;
        let char_idx = lower[..abs_byte].chars().count();
        let start_col = col_map.get(char_idx).map_or(char_idx, |&(s, _)| s);
        let end_char = (char_idx + q_chars).saturating_sub(1);
        let end_col = col_map.get(end_char).map_or(start_col + 1, |&(_, e)| e);
        matches.push(SearchMatch {
            grid_line: line_i,
            col: start_col,
            len_cols: end_col.saturating_sub(start_col).max(1),
        });
        if matches.len() >= max_matches {
            *capped = true;
            return;
        }
        let advance = lower[abs_byte..].chars().next().map_or(1, char::len_utf8);
        byte_pos = abs_byte + advance;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::theme::terminal_theme;

    #[test]
    fn emulator_parses_ansi_colors_cursor_and_alt_screen() {
        let mut emu = TerminalEmulator::new(40, 10);
        emu.feed_bytes(b"\x1b[32mPASS\x1b[0m build\r\nnext");
        let theme = terminal_theme(ThemeId::Dark, false);
        let snap = emu.snapshot(&theme, None);
        assert_eq!(&*snap.lines[0].text, "PASS build");
        assert_eq!(&*snap.lines[1].text, "next");
        assert!(!snap.lines[0].spans.is_empty());
        assert_eq!(snap.cursor.map(|c| (c.row, c.col)), Some((1, 4)));

        // Repeated snapshot at same generation returns identical Arc cache entry.
        let snap2 = emu.snapshot(&theme, None);
        assert!(Arc::ptr_eq(&snap, &snap2));

        // Unchanged rows reuse identical Rc<str> / Rc<[Span]> allocations across partial updates.
        emu.feed_bytes(b"!");
        let snap3 = emu.snapshot(&theme, None);
        assert!(Rc::ptr_eq(&snap.lines[0].text, &snap3.lines[0].text));
        assert_eq!(&*snap3.lines[1].text, "next!");

        // Alternate screen switch clears visible viewport without clobbering primary.
        emu.feed_bytes(b"\x1b[?1049h\x1b[2J\x1b[HALT");
        let alt_snap = emu.snapshot(&theme, None);
        assert_eq!(&*alt_snap.lines[0].text, "ALT");

        emu.feed_bytes(b"\x1b[?1049l");
        let restored = emu.snapshot(&theme, None);
        assert_eq!(&*restored.lines[0].text, "PASS build");
    }

    #[test]
    fn emulator_scrollback_multi_match_search_and_scroll_to_line() {
        let mut emu = TerminalEmulator::new(40, 4);
        for i in 0..20 {
            emu.feed_bytes(format!("line-{i:02} alpha alpha\r\n").as_bytes());
        }
        let (matches, capped) = emu.search_all("alpha", 200);
        assert!(!capped);
        assert_eq!(matches.len(), 40);

        let line02 = emu.search_visible_and_scrollback("line-02");
        assert_eq!(line02.len(), 1);
        emu.scroll_to_grid_line(line02[0].grid_line);
        assert!(emu.display_offset() > 0);
        emu.scroll_to_bottom();
        assert_eq!(emu.display_offset(), 0);
    }

    #[test]
    fn search_all_prioritizes_visible_viewport_before_older_scrollback() {
        let mut emu = TerminalEmulator::new(40, 4);
        // Push 250 older matches into scrollback, then a distinct visible match on screen.
        for i in 0..250 {
            emu.feed_bytes(format!("old-{i:03} needle\r\n").as_bytes());
        }
        emu.feed_bytes(b"visible needle on screen");

        let (matches, capped) = emu.search_all("needle", 200);
        assert!(capped);
        assert_eq!(matches.len(), 200);
        // Visible bottom screen row must be present despite 250 older scrollback matches.
        assert!(
            matches.iter().any(|m| m.grid_line >= 0),
            "expected visible viewport match to survive 200-match cap"
        );
    }

    #[test]
    fn dec_mode_2026_buffers_atomic_frames_and_flushes_on_timeout() {
        let mut emu = TerminalEmulator::new(40, 4);
        let theme = terminal_theme(ThemeId::Dark, false);
        emu.feed_bytes(b"frame-1");
        let snap1 = emu.snapshot(&theme, None);
        assert_eq!(&*snap1.lines[0].text, "frame-1");
        let gen1 = emu.generation();

        // Enter DEC 2026 synchronized output and emit partial frame without ESU.
        emu.feed_bytes(b"\x1b[?2026h\x1b[2J\x1b[Hframe-2-part1");
        assert!(emu.is_sync_active());
        assert_eq!(
            emu.generation(),
            gen1,
            "purely buffered sync chunk must not bump gen"
        );
        let mid = emu.snapshot(&theme, None);
        assert!(Arc::ptr_eq(&snap1, &mid));
        assert_eq!(&*mid.lines[0].text, "frame-1");

        // End synchronized output: entire frame lands atomically.
        emu.feed_bytes(b"-part2\x1b[?2026l");
        assert!(!emu.is_sync_active());
        let snap2 = emu.snapshot(&theme, None);
        assert_eq!(&*snap2.lines[0].text, "frame-2-part1-part2");

        // Simulate a crashed app leaving sync mode open -> safety timeout flushes.
        emu.feed_bytes(b"\x1b[?2026h\x1b[2J\x1b[Hcrashed-frame");
        assert!(emu.is_sync_active());
        emu.processor.sync_timeout().force_expire();
        assert!(emu.flush_expired_sync());
        assert!(!emu.is_sync_active());
        let recovered = emu.snapshot(&theme, None);
        assert_eq!(&*recovered.lines[0].text, "crashed-frame");
    }

    #[test]
    fn sgr_dim_applies_before_inverse_and_supports_sgr58_underlines_and_osc_colors() {
        let mut emu = TerminalEmulator::new(40, 4);
        let theme = terminal_theme(ThemeId::Dark, false);
        // DIM + INVERSE on red text: original red fg is dimmed BEFORE becoming bg.
        emu.feed_bytes(b"\x1b[2;7;31mX\x1b[0m ");
        // SGR 4:3 (undercurl) + SGR 58:2::0:255:0 (green underline color).
        emu.feed_bytes(b"\x1b[4:3;58:2::0:255:0mcurl\x1b[0m ");
        // Strikeout
        emu.feed_bytes(b"\x1b[9mcut\x1b[0m");

        let snap = emu.snapshot(&theme, None);
        let first_span = &snap.lines[0].spans[0];
        assert_eq!(first_span.color, Some(theme.bg));
        assert_eq!(first_span.bg, None);
        assert_eq!(
            snap.lines[0].bg_runs.first().copied(),
            Some((0, 1, theme.red.alpha(0.65)))
        );
        assert_eq!(snap.lines[0].decorations.len(), 1);
        assert_eq!(snap.lines[0].strikes.len(), 1);

        // OSC 10/11 dynamic override + query replies.
        emu.feed_bytes(b"\x1b]11;#112233\x07\x1b]11;?\x07\x1b]4;1;#aa5500\x07\x1b]4;1;?\x07");
        let events = emu.drain_events();
        let replies: Vec<&str> = events
            .iter()
            .filter_map(|e| match e {
                EmulatorEvent::PtyWrite(s) => Some(s.as_str()),
                _ => None,
            })
            .collect();
        assert!(
            replies.iter().any(|r| r.contains("11;rgb:1111/2222/3333")),
            "expected OSC 11 query reply, got {replies:?}"
        );
        assert!(
            replies.iter().any(|r| r.contains("4;1;rgb:aaaa/5555/0000")),
            "expected OSC 4 query reply, got {replies:?}"
        );
        let snap_osc = emu.snapshot(&theme, None);
        assert_eq!(snap_osc.bg_override, Some(Color::srgb_u8(0x11, 0x22, 0x33)));
    }

    #[test]
    fn adjacent_bg_cells_merge_into_bg_runs_without_inline_span_bg() {
        let mut emu = TerminalEmulator::new(20, 2);
        let theme = terminal_theme(ThemeId::Dark, true);
        emu.feed_bytes(b"\x1b[48;5;16mABCD\x1b[0m");
        let snap = emu.snapshot(&theme, None);
        let line = &snap.lines[0];
        let expected = theme.extended_ansi.unwrap()[0];
        assert_eq!(line.bg_runs.as_ref(), &[(0, 4, expected)]);
        assert!(line.spans.iter().all(|s| s.bg.is_none()));
    }

    #[test]
    fn emulator_links_join_wrapped_lines_and_parse_osc8() {
        let mut emu = TerminalEmulator::new(20, 4);
        emu.feed_bytes(b"visit https://example.com/very-long-path\r\n");
        assert_eq!(
            emu.link_at_viewport_cell(0, 10),
            Some(TerminalLinkTarget::WebUrl(
                "https://example.com/very-long-path".into()
            ))
        );
        assert_eq!(
            emu.link_at_viewport_cell(1, 3),
            Some(TerminalLinkTarget::WebUrl(
                "https://example.com/very-long-path".into()
            ))
        );

        let mut osc = TerminalEmulator::new(40, 4);
        osc.feed_bytes(b"\x1b]8;;selt-transcript://7\x07fold row\x1b]8;;\x07\r\n");
        assert_eq!(
            osc.link_at_viewport_cell(0, 2),
            Some(TerminalLinkTarget::TranscriptFold(7))
        );
        // ST-terminated OSC 8 file link (as emitted by `selt-agent` markdown renderer) stays clickable
        // across explicit row wraps.
        osc.feed_bytes(
            b"\x1b]8;;file://selt.local/?target=docs%2Fseo%2F01-base-tecnica.md\x1b\\\x1b[36m\x1b[4mPlan de la\x1b[0m\x1b]8;;\x1b\\\r\n\
              \x1b]8;;file://selt.local/?target=docs%2Fseo%2F01-base-tecnica.md\x1b\\\x1b[36m\x1b[4mFase 1\x1b[0m\x1b]8;;\x1b\\\r\n",
        );
        let expected = Some(TerminalLinkTarget::File {
            path: "docs/seo/01-base-tecnica.md".into(),
            line: None,
            column: None,
        });
        assert_eq!(osc.link_at_viewport_cell(1, 3), expected);
        assert_eq!(osc.link_at_viewport_cell(2, 2), expected);
    }

    #[test]
    fn emulator_selection_select_all_and_clear() {
        let mut emu = TerminalEmulator::new(40, 4);
        emu.feed_bytes(b"hello world\r\nsecond line");

        assert!(!emu.has_selection());
        emu.start_selection(0, 0, false, 1);
        assert!(!emu.has_selection(), "zero-width click should be empty");
        emu.update_selection(0, 4, true);
        assert!(emu.has_selection());
        assert_eq!(emu.selected_text().as_deref(), Some("hello"));

        emu.clear_selection();
        assert!(!emu.has_selection());
        assert!(emu.selected_text().is_none());

        emu.select_all();
        assert!(emu.has_selection());
        let all = emu.selected_text().unwrap();
        assert!(all.contains("hello world"));
        assert!(all.contains("second line"));
    }

    #[test]
    fn emulator_captures_osc52_clipboard_store() {
        let mut emu = TerminalEmulator::new(40, 4);
        // "hola mundo" base64 = "aG9sYSBtdW5kbw=="
        emu.feed_bytes(b"\x1b]52;c;aG9sYSBtdW5kbw==\x07");
        let events = emu.drain_events();
        assert!(
            events
                .iter()
                .any(|e| matches!(e, EmulatorEvent::ClipboardStore(s) if s == "hola mundo")),
            "expected OSC 52 ClipboardStore event, got {events:?}"
        );

        // Large multi-screen copy payload (~60 KiB) must also survive OSC 52 parsing intact.
        let large_text = "LONG_AGENT_OUTPUT_LINE_0123456789\n".repeat(1_800);
        let b64 = {
            const TABLE: &[u8; 64] =
                b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
            let src = large_text.as_bytes();
            let mut out = String::with_capacity(src.len().div_ceil(3) * 4);
            for chunk in src.chunks(3) {
                let b0 = chunk[0] as u32;
                let b1 = *chunk.get(1).unwrap_or(&0) as u32;
                let b2 = *chunk.get(2).unwrap_or(&0) as u32;
                let n = (b0 << 16) | (b1 << 8) | b2;
                out.push(TABLE[((n >> 18) & 63) as usize] as char);
                out.push(TABLE[((n >> 12) & 63) as usize] as char);
                out.push(if chunk.len() > 1 {
                    TABLE[((n >> 6) & 63) as usize] as char
                } else {
                    '='
                });
                out.push(if chunk.len() > 2 {
                    TABLE[(n & 63) as usize] as char
                } else {
                    '='
                });
            }
            out
        };
        let osc = format!("\x1b]52;c;{b64}\x07");
        emu.feed_bytes(osc.as_bytes());
        let large_events = emu.drain_events();
        assert!(
            large_events
                .iter()
                .any(|e| matches!(e, EmulatorEvent::ClipboardStore(s) if *s == large_text)),
            "expected large 60 KiB OSC 52 payload to round-trip intact, got {} events",
            large_events.len()
        );
    }

    #[test]
    fn cursor_on_wide_char_spacer_snaps_to_owning_wide_cell() {
        let mut emu = TerminalEmulator::new(20, 4);
        let theme = terminal_theme(ThemeId::Dark, false);
        // "ab漢cd": col 0='a', col 1='b', col 2='漢' (wide), col 3=spacer, col 4='c', col 5='d'.
        // Move cursor to 1-based col 4 (0-based col 3, the WIDE_CHAR_SPACER cell).
        emu.feed_bytes("ab漢cd\x1b[1;4H".as_bytes());
        let snap = emu.snapshot(&theme, None);
        let cursor = snap.cursor.expect("visible cursor");
        assert_eq!(cursor.row, 0);
        assert_eq!(cursor.col, 2);
        assert!(cursor.wide);
        assert_eq!(cursor.byte_offset, "ab".len());
        assert_eq!(cursor.trailing_cols, 0);
        assert_eq!(cursor.cell_char, Some('漢'));
    }

    #[test]
    fn scan_line_matches_handles_unicode_case_expansion_and_wide_chars() {
        let mut emu = TerminalEmulator::new(40, 4);
        // 'İ' (U+0130) lowercases to 2 chars ('i' + U+0307) in Rust; columns after it must not drift.
        emu.feed_bytes("İabc needle\r\nab漢cd".as_bytes());

        let (needle_matches, _) = emu.search_all("needle", 50);
        assert_eq!(needle_matches.len(), 1);
        assert_eq!(needle_matches[0].grid_line, 0);
        assert_eq!(needle_matches[0].col, 5);
        assert_eq!(needle_matches[0].len_cols, 6);

        let (dotted_matches, _) = emu.search_all("İ", 50);
        assert_eq!(dotted_matches.len(), 1);
        assert_eq!(dotted_matches[0].col, 0);
        assert_eq!(dotted_matches[0].len_cols, 1);

        let (wide_matches, _) = emu.search_all("漢", 50);
        assert_eq!(wide_matches.len(), 1);
        assert_eq!(wide_matches[0].grid_line, 1);
        assert_eq!(wide_matches[0].col, 2);
        assert_eq!(wide_matches[0].len_cols, 2);
    }

    #[test]
    fn recent_text_extracts_scrollback_trims_blanks_and_truncates_utf8_tail() {
        let mut emu = TerminalEmulator::new(40, 4);
        emu.feed_bytes("line-01\r\nline-02\r\nline-03\r\nline-04\r\nline-05 漢\r\n".as_bytes());
        let all = emu.recent_text(10, 1024);
        assert_eq!(all, "line-01\nline-02\nline-03\nline-04\nline-05 漢");

        let last_two = emu.recent_text(2, 1024);
        assert_eq!(last_two, "line-04\nline-05 漢");

        let tail = emu.recent_text(10, 6);
        assert!(tail.starts_with('…'));
        assert!(tail.ends_with("05 漢"));
        assert_eq!(tail.chars().count(), 6);

        // Soft-wrapped rows (Flags::WRAPLINE) must stitch into one unbroken logical line
        // so secrets/URLs straddling the viewport width are never split by '\n'.
        let mut narrow = TerminalEmulator::new(16, 4);
        narrow.feed_bytes(b"token=sk-secret-wrap-1234567890\r\n");
        let stitched = narrow.recent_text(10, 1024);
        assert_eq!(stitched, "token=sk-secret-wrap-1234567890");
    }
}
