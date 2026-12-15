//! `alacritty_terminal` VTE/grid emulator wrapper and cached Rune `Span` snapshot builder.

use std::cell::RefCell;
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::sync::{Arc, Mutex};

use alacritty_terminal::Term;
use alacritty_terminal::event::{Event as AlacrittyEvent, EventListener};
use alacritty_terminal::grid::{Dimensions, Scroll};
use alacritty_terminal::index::{Column, Line, Point, Side};
use alacritty_terminal::selection::{Selection, SelectionType};
use alacritty_terminal::term::cell::Flags;
use alacritty_terminal::term::{Config, TermMode};
use alacritty_terminal::vte::ansi::{Color as AnsiColor, CursorShape, NamedColor, Processor};
use rune::{Color, Span};
use selt_shared::preferences::ThemeId;

use crate::find::SearchMatch;
use crate::input::normalize_copied_terminal_text;
use crate::keyboard_mode::PtyKeyboardModeTracker;
use crate::links::{TerminalLinkTarget, link_at_col, parse_osc8_hyperlink};
use crate::theme::{TerminalTheme, resolve_color};

const SCROLLBACK_HISTORY_LINES: usize = 10_000;
const MAX_LINK_LINE_CELLS: usize = 16_384;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EmulatorEvent {
    Title(String),
    PtyWrite(String),
    Bell,
    Exit,
}

#[derive(Clone, Default)]
pub struct EventProxy {
    events: Arc<Mutex<Vec<EmulatorEvent>>>,
}

impl EventProxy {
    pub fn drain(&self) -> Vec<EmulatorEvent> {
        let Ok(mut guard) = self.events.lock() else {
            return Vec::new();
        };
        std::mem::take(&mut *guard)
    }
}

impl EventListener for EventProxy {
    fn send_event(&self, event: AlacrittyEvent) {
        let mapped = match event {
            AlacrittyEvent::Title(title) => Some(EmulatorEvent::Title(title)),
            AlacrittyEvent::ResetTitle => Some(EmulatorEvent::Title(String::new())),
            AlacrittyEvent::PtyWrite(bytes) => Some(EmulatorEvent::PtyWrite(bytes)),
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
    pub text: String,
    pub spans: Vec<Span>,
    pub strikeout_cols: Vec<(usize, usize, Color)>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RenderedCursor {
    pub row: usize,
    pub col: usize,
    pub shape: CursorShape,
}

#[derive(Clone, Debug)]
pub struct TerminalSnapshot {
    pub cols: usize,
    pub rows: usize,
    pub lines: Vec<RenderedLine>,
    pub cursor: Option<RenderedCursor>,
    pub display_offset: usize,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct SnapshotCacheKey {
    generation: u64,
    theme_id: ThemeId,
    is_core_agent: bool,
    highlights_hash: u64,
}

pub struct TerminalEmulator {
    term: Term<EventProxy>,
    processor: Processor,
    proxy: EventProxy,
    keyboard_mode: PtyKeyboardModeTracker,
    cols: usize,
    rows: usize,
    generation: u64,
    cached_snapshot: RefCell<Option<(SnapshotCacheKey, Arc<TerminalSnapshot>)>>,
}

impl TerminalEmulator {
    pub fn new(cols: usize, rows: usize) -> Self {
        let cols = cols.max(2);
        let rows = rows.max(1);
        let proxy = EventProxy::default();
        let config = Config {
            scrolling_history: SCROLLBACK_HISTORY_LINES,
            ..Config::default()
        };
        let term = Term::new(config, &GridSize { cols, rows }, proxy.clone());
        Self {
            term,
            processor: Processor::new(),
            proxy,
            keyboard_mode: PtyKeyboardModeTracker::default(),
            cols,
            rows,
            generation: 0,
            cached_snapshot: RefCell::new(None),
        }
    }

    fn bump_gen(&mut self) {
        self.generation = self.generation.wrapping_add(1);
    }

    pub fn generation(&self) -> u64 {
        self.generation
    }

    pub fn modifier_reporting(&self) -> bool {
        self.keyboard_mode.modifier_reporting()
    }

    pub fn application_cursor(&self) -> bool {
        self.keyboard_mode.application_cursor()
    }

    pub fn feed_bytes(&mut self, bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }
        self.keyboard_mode.feed(bytes);
        self.processor.advance(&mut self.term, bytes);
        self.bump_gen();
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
        self.bump_gen();
    }

    pub fn scroll_lines(&mut self, delta: i32) {
        if delta != 0 {
            self.term.scroll_display(Scroll::Delta(delta));
            self.bump_gen();
        }
    }

    pub fn scroll_to_bottom(&mut self) {
        if self.display_offset() != 0 {
            self.term.scroll_display(Scroll::Bottom);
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

    pub fn mode_flags(&self) -> TermMode {
        *self.term.mode()
    }

    pub fn cols(&self) -> usize {
        self.cols
    }

    pub fn rows(&self) -> usize {
        self.rows
    }

    pub fn drain_events(&self) -> Vec<EmulatorEvent> {
        self.proxy.drain()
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
        self.bump_gen();
    }

    pub fn update_selection(&mut self, row: usize, col: usize, right_half: bool) {
        let point = self.viewport_point(row, col);
        let side = if right_half { Side::Right } else { Side::Left };
        if let Some(sel) = &mut self.term.selection {
            sel.update(point, side);
            self.bump_gen();
        }
    }

    pub fn clear_selection(&mut self) {
        if self.term.selection.is_some() {
            self.term.selection = None;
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
        self.bump_gen();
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
        if let Some((cached_key, cached)) = &*self.cached_snapshot.borrow()
            && *cached_key == key
        {
            return Arc::clone(cached);
        }

        let built = Arc::new(self.build_snapshot(theme, highlights));
        *self.cached_snapshot.borrow_mut() = Some((key, Arc::clone(&built)));
        built
    }

    fn build_snapshot(
        &self,
        theme: &TerminalTheme,
        highlights: Option<(&[SearchMatch], usize)>,
    ) -> TerminalSnapshot {
        let content = self.term.renderable_content();
        let rows = self.rows;
        let display_offset = content.display_offset;

        #[derive(Clone, Copy, PartialEq)]
        struct CellStyle {
            fg: Color,
            bg: Option<Color>,
            bold: bool,
            italic: bool,
            underline: Option<Color>,
            strikeout: bool,
        }

        let mut row_texts: Vec<String> = vec![String::new(); rows];
        let mut row_styles: Vec<Vec<(usize, usize, usize, CellStyle)>> = vec![Vec::new(); rows];
        let mut row_last_non_default: Vec<usize> = vec![0; rows];

        for indexed in content.display_iter {
            let point = indexed.point;
            let row_i = point.line.0 + display_offset as i32;
            if row_i < 0 || row_i >= rows as i32 {
                continue;
            }
            let r = row_i as usize;
            let cell = indexed.cell;
            if cell
                .flags
                .intersects(Flags::WIDE_CHAR_SPACER | Flags::LEADING_WIDE_CHAR_SPACER)
            {
                continue;
            }

            let selected = content.selection.is_some_and(|sel| sel.contains(point));
            let highlight_kind = highlights.and_then(|(matches, active_idx)| {
                let col_idx = point.column.0;
                let mut found: Option<bool> = None;
                for (i, m) in matches.iter().enumerate() {
                    if m.grid_line == point.line.0
                        && col_idx >= m.col
                        && col_idx < m.col + m.len_cols
                    {
                        if i == active_idx {
                            return Some(true);
                        }
                        found = Some(false);
                    }
                }
                found
            });

            let mut fg = resolve_color(cell.fg, theme);
            let mut bg = match cell.bg {
                AnsiColor::Named(NamedColor::Background) => None,
                other => Some(resolve_color(other, theme)),
            };

            if cell.flags.contains(Flags::INVERSE) {
                let prev_fg = fg;
                let prev_bg = bg.unwrap_or(theme.bg);
                fg = prev_bg;
                bg = Some(prev_fg);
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

            if cell.flags.contains(Flags::DIM) {
                fg = fg.alpha(0.65);
            }
            if cell.flags.contains(Flags::HIDDEN) {
                fg = bg.unwrap_or(theme.bg);
            }

            let bold = cell.flags.contains(Flags::BOLD);
            let italic = cell.flags.contains(Flags::ITALIC);
            let underline = if cell.flags.intersects(Flags::ALL_UNDERLINES) {
                Some(fg)
            } else {
                None
            };
            let strikeout = cell.flags.contains(Flags::STRIKEOUT);

            let style = CellStyle {
                fg,
                bg,
                bold,
                italic,
                underline,
                strikeout,
            };

            let line_buf = &mut row_texts[r];
            let start = line_buf.len();
            let ch = if cell.c == '\0' { ' ' } else { cell.c };
            line_buf.push(ch);
            if let Some(extra) = cell.zerowidth() {
                for zc in extra {
                    line_buf.push(*zc);
                }
            }
            let end = line_buf.len();

            let is_non_blank_or_styled =
                ch != ' ' || bg.is_some() || underline.is_some() || strikeout;
            if is_non_blank_or_styled {
                row_last_non_default[r] = end;
            }

            let col_start = point.column.0;
            let col_end = if cell.flags.contains(Flags::WIDE_CHAR) {
                col_start + 2
            } else {
                col_start + 1
            };

            let runs = &mut row_styles[r];
            if let Some((_, prev_end, prev_col_end, prev_style)) = runs.last_mut()
                && *prev_end == start
                && *prev_style == style
            {
                *prev_end = end;
                *prev_col_end = col_end;
            } else {
                runs.push((start, end, col_start, style));
                if let Some(last) = runs.last_mut() {
                    last.2 = col_end;
                }
                let _ = col_start;
            }
        }

        let lines = row_texts
            .into_iter()
            .zip(row_styles)
            .zip(row_last_non_default)
            .map(|((mut text_str, runs), trim_len)| {
                let mut strikeout_cols = Vec::new();
                let mut spans = Vec::new();
                let mut char_col = 0usize;
                let mut prev_byte = 0usize;
                for (start, end, col_end, st) in runs {
                    if start > prev_byte {
                        char_col += text_str[prev_byte..start.min(text_str.len())]
                            .chars()
                            .count();
                    }
                    let span_cols = text_str[start..end.min(text_str.len())].chars().count();
                    if st.strikeout {
                        let _ = col_end;
                        strikeout_cols.push((char_col, char_col + span_cols, st.fg));
                    }
                    char_col += span_cols;
                    prev_byte = end;

                    if start >= trim_len {
                        continue;
                    }
                    let clamped_end = end.min(trim_len);
                    let is_default = st.fg == theme.fg
                        && st.bg.is_none()
                        && !st.bold
                        && !st.italic
                        && st.underline.is_none();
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
                    if let Some(bg_c) = st.bg {
                        span = span.bg(bg_c, 0.0);
                    }
                    if let Some(ul_c) = st.underline {
                        span.underline = Some(ul_c);
                    }
                    spans.push(span);
                }
                text_str.truncate(trim_len);
                RenderedLine {
                    text: text_str,
                    spans,
                    strikeout_cols,
                }
            })
            .collect();

        let cursor_line = content.cursor.point.line.0 + display_offset as i32;
        let cursor = if display_offset == 0
            && content.cursor.shape != CursorShape::Hidden
            && cursor_line >= 0
            && cursor_line < rows as i32
        {
            Some(RenderedCursor {
                row: cursor_line as usize,
                col: content
                    .cursor
                    .point
                    .column
                    .0
                    .min(self.cols.saturating_sub(1)),
                shape: content.cursor.shape,
            })
        } else {
            None
        };

        TerminalSnapshot {
            cols: self.cols,
            rows: self.rows,
            lines,
            cursor,
            display_offset,
        }
    }

    pub fn search_all(&self, query: &str, max_matches: usize) -> (Vec<SearchMatch>, bool) {
        let q = query.trim().to_lowercase();
        if q.is_empty() || max_matches == 0 {
            return (Vec::new(), false);
        }
        let grid = self.term.grid();
        let top = -(grid.history_size() as i32);
        let bottom = grid.screen_lines() as i32;
        let mut matches = Vec::new();
        let mut capped = false;
        let q_chars = q.chars().count();

        for line_i in top..bottom {
            let row_cells = &grid[Line(line_i)];
            let mut row_text = String::with_capacity(self.cols);
            let mut col_map: Vec<usize> = Vec::with_capacity(self.cols);
            for col in 0..self.cols {
                let cell = &row_cells[Column(col)];
                if cell
                    .flags
                    .intersects(Flags::WIDE_CHAR_SPACER | Flags::LEADING_WIDE_CHAR_SPACER)
                {
                    continue;
                }
                row_text.push(if cell.c == '\0' { ' ' } else { cell.c });
                col_map.push(col);
            }
            let trimmed = row_text.trim_end();
            if trimmed.is_empty() {
                continue;
            }
            let lower = trimmed.to_lowercase();
            let mut byte_pos = 0usize;
            while let Some(rel) = lower[byte_pos..].find(&q) {
                let abs_byte = byte_pos + rel;
                let char_idx = lower[..abs_byte].chars().count();
                let start_col = col_map.get(char_idx).copied().unwrap_or(char_idx);
                let end_char = (char_idx + q_chars).saturating_sub(1);
                let end_col = col_map.get(end_char).copied().unwrap_or(start_col) + 1;
                matches.push(SearchMatch {
                    grid_line: line_i,
                    col: start_col,
                    len_cols: end_col.saturating_sub(start_col).max(1),
                    preview: trimmed.to_string(),
                });
                if matches.len() >= max_matches {
                    capped = true;
                    break;
                }
                let advance = lower[abs_byte..].chars().next().map_or(1, char::len_utf8);
                byte_pos = abs_byte + advance;
            }
            if capped {
                break;
            }
        }
        (matches, capped)
    }

    pub fn search_visible_and_scrollback(&self, query: &str) -> Vec<SearchMatch> {
        self.search_all(query, 200).0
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
        assert_eq!(snap.lines[0].text, "PASS build");
        assert_eq!(snap.lines[1].text, "next");
        assert!(!snap.lines[0].spans.is_empty());
        assert_eq!(snap.cursor.map(|c| (c.row, c.col)), Some((1, 4)));

        // Repeated snapshot at same generation returns identical Arc cache entry.
        let snap2 = emu.snapshot(&theme, None);
        assert!(Arc::ptr_eq(&snap, &snap2));

        // Alternate screen switch clears visible viewport without clobbering primary.
        emu.feed_bytes(b"\x1b[?1049h\x1b[2J\x1b[HALT");
        let alt_snap = emu.snapshot(&theme, None);
        assert_eq!(alt_snap.lines[0].text, "ALT");

        emu.feed_bytes(b"\x1b[?1049l");
        let restored = emu.snapshot(&theme, None);
        assert_eq!(restored.lines[0].text, "PASS build");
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
    }

    #[test]
    fn emulator_selection_select_all_and_clear() {
        let mut emu = TerminalEmulator::new(40, 4);
        emu.feed_bytes(b"hello world\r\nsecond line");

        emu.start_selection(0, 0, false, 1);
        emu.update_selection(0, 4, true);
        assert_eq!(emu.selected_text().as_deref(), Some("hello"));

        emu.clear_selection();
        assert!(emu.selected_text().is_none());

        emu.select_all();
        let all = emu.selected_text().unwrap();
        assert!(all.contains("hello world"));
        assert!(all.contains("second line"));
    }
}
