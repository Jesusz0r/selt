//! `alacritty_terminal` VTE/grid emulator wrapper and Rune `Span` snapshot builder.

use std::sync::{Arc, Mutex};

use alacritty_terminal::Term;
use alacritty_terminal::event::{Event as AlacrittyEvent, EventListener};
use alacritty_terminal::grid::{Dimensions, Scroll};
use alacritty_terminal::index::{Column, Line, Point, Side};
use alacritty_terminal::selection::{Selection, SelectionType};
use alacritty_terminal::term::cell::Flags;
use alacritty_terminal::term::{Config, TermMode};
use alacritty_terminal::vte::ansi::{Color as AnsiColor, CursorShape, NamedColor, Processor, Rgb};
use rune::{Color, Span};
use selt_editor::kit::SeltPalette;

const SCROLLBACK_HISTORY_LINES: usize = 10_000;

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

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SearchMatch {
    pub grid_line: i32,
    pub col: usize,
    pub preview: String,
}

pub struct TerminalEmulator {
    term: Term<EventProxy>,
    processor: Processor,
    proxy: EventProxy,
    cols: usize,
    rows: usize,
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
            cols,
            rows,
        }
    }

    pub fn feed_bytes(&mut self, bytes: &[u8]) {
        self.processor.advance(&mut self.term, bytes);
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
    }

    pub fn scroll_lines(&mut self, delta: i32) {
        if delta != 0 {
            self.term.scroll_display(Scroll::Delta(delta));
        }
    }

    pub fn scroll_to_bottom(&mut self) {
        self.term.scroll_display(Scroll::Bottom);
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
    }

    pub fn update_selection(&mut self, row: usize, col: usize, right_half: bool) {
        let point = self.viewport_point(row, col);
        let side = if right_half { Side::Right } else { Side::Left };
        if let Some(sel) = &mut self.term.selection {
            sel.update(point, side);
        }
    }

    pub fn clear_selection(&mut self) {
        self.term.selection = None;
    }

    pub fn select_all(&mut self) {
        let top = self.term.grid().topmost_line();
        let bottom = self.term.grid().bottommost_line();
        let last_col = self.term.grid().last_column();
        let mut sel = Selection::new(SelectionType::Lines, Point::new(top, Column(0)), Side::Left);
        sel.update(Point::new(bottom, last_col), Side::Right);
        sel.include_all();
        self.term.selection = Some(sel);
    }

    pub fn selected_text(&self) -> Option<String> {
        self.term
            .selection_to_string()
            .map(|s| s.trim_end_matches('\n').to_string())
            .filter(|s| !s.is_empty())
    }

    pub fn clear_screen(&mut self) {
        self.clear_selection();
        self.feed_bytes(b"\x1b[2J\x1b[3J\x1b[H");
    }

    /// Returns the plain text on viewport row `row` (for link click hit-testing).
    pub fn visible_line_text(&self, row: usize) -> String {
        let content = self.term.renderable_content();
        let display_offset = content.display_offset;
        let mut line = String::with_capacity(self.cols);
        for indexed in content.display_iter {
            let row_i = indexed.point.line.0 + display_offset as i32;
            if row_i < 0 || row_i as usize != row {
                continue;
            }
            if indexed
                .cell
                .flags
                .intersects(Flags::WIDE_CHAR_SPACER | Flags::LEADING_WIDE_CHAR_SPACER)
            {
                continue;
            }
            let ch = if indexed.cell.c == '\0' {
                ' '
            } else {
                indexed.cell.c
            };
            line.push(ch);
        }
        line.trim_end().to_string()
    }

    pub fn snapshot(&self, p: SeltPalette) -> TerminalSnapshot {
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
        }

        let mut row_texts: Vec<String> = vec![String::new(); rows];
        let mut row_styles: Vec<Vec<(usize, usize, CellStyle)>> = vec![Vec::new(); rows];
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
            let mut fg = resolve_color(cell.fg, p, true);
            let mut bg = match cell.bg {
                AnsiColor::Named(NamedColor::Background) => None,
                other => Some(resolve_color(other, p, false)),
            };

            if cell.flags.contains(Flags::INVERSE) || selected {
                let prev_fg = fg;
                let prev_bg = bg.unwrap_or(p.bg);
                fg = if selected { p.text } else { prev_bg };
                bg = Some(if selected {
                    p.accent.alpha(0.32)
                } else {
                    prev_fg
                });
            }

            if cell.flags.contains(Flags::DIM) {
                fg = fg.alpha(0.65);
            }
            if cell.flags.contains(Flags::HIDDEN) {
                fg = bg.unwrap_or(p.bg);
            }

            let bold = cell.flags.contains(Flags::BOLD);
            let italic = cell.flags.contains(Flags::ITALIC);
            let underline = if cell.flags.intersects(Flags::ALL_UNDERLINES) {
                Some(fg)
            } else {
                None
            };

            let style = CellStyle {
                fg,
                bg,
                bold,
                italic,
                underline,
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

            let is_non_blank_or_styled = ch != ' ' || bg.is_some() || underline.is_some();
            if is_non_blank_or_styled {
                row_last_non_default[r] = end;
            }

            let runs = &mut row_styles[r];
            if let Some((_, prev_end, prev_style)) = runs.last_mut()
                && *prev_end == start
                && *prev_style == style
            {
                *prev_end = end;
            } else {
                runs.push((start, end, style));
            }
        }

        let lines = row_texts
            .into_iter()
            .zip(row_styles)
            .zip(row_last_non_default)
            .map(|((mut text_str, runs), trim_len)| {
                text_str.truncate(trim_len);
                let mut spans = Vec::new();
                for (start, end, st) in runs {
                    if start >= trim_len {
                        break;
                    }
                    let clamped_end = end.min(trim_len);
                    let is_default = st.fg == p.text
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
                RenderedLine {
                    text: text_str,
                    spans,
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

    pub fn search_visible_and_scrollback(&self, query: &str) -> Vec<SearchMatch> {
        let q = query.trim().to_ascii_lowercase();
        if q.is_empty() {
            return Vec::new();
        }
        let grid = self.term.grid();
        let top = -(grid.history_size() as i32);
        let bottom = grid.screen_lines() as i32;
        let mut matches = Vec::new();

        for line_i in top..bottom {
            let row_cells = &grid[Line(line_i)];
            let mut row_text = String::with_capacity(self.cols);
            for col in 0..self.cols {
                let cell = &row_cells[Column(col)];
                if cell
                    .flags
                    .intersects(Flags::WIDE_CHAR_SPACER | Flags::LEADING_WIDE_CHAR_SPACER)
                {
                    continue;
                }
                row_text.push(if cell.c == '\0' { ' ' } else { cell.c });
            }
            let trimmed = row_text.trim_end();
            if trimmed.is_empty() {
                continue;
            }
            let lower = trimmed.to_ascii_lowercase();
            if let Some(col) = lower.find(&q) {
                matches.push(SearchMatch {
                    grid_line: line_i,
                    col,
                    preview: trimmed.to_string(),
                });
                if matches.len() >= 200 {
                    break;
                }
            }
        }
        matches
    }
}

fn is_light_bg(p: SeltPalette) -> bool {
    (0.2126 * p.bg.r + 0.7152 * p.bg.g + 0.0722 * p.bg.b) > 0.5
}

fn rgb(r: u8, g: u8, b: u8) -> Color {
    Color::srgb_u8(r, g, b)
}

fn resolve_named_color(named: NamedColor, p: SeltPalette) -> Color {
    let light = is_light_bg(p);
    match named {
        NamedColor::Foreground | NamedColor::BrightForeground => p.text,
        NamedColor::DimForeground => p.text_dim,
        NamedColor::Background | NamedColor::DimBlack => p.bg,
        NamedColor::Cursor => p.accent,
        NamedColor::Black => {
            if light {
                rgb(24, 28, 36)
            } else {
                rgb(36, 42, 54)
            }
        }
        NamedColor::BrightBlack => p.text_dim,
        NamedColor::Red | NamedColor::DimRed => p.red,
        NamedColor::BrightRed => {
            if light {
                rgb(205, 42, 42)
            } else {
                rgb(255, 118, 118)
            }
        }
        NamedColor::Green | NamedColor::DimGreen => p.green,
        NamedColor::BrightGreen => {
            if light {
                rgb(28, 138, 62)
            } else {
                rgb(122, 224, 150)
            }
        }
        NamedColor::Yellow | NamedColor::DimYellow => p.accent,
        NamedColor::BrightYellow => {
            if light {
                rgb(176, 110, 10)
            } else {
                rgb(255, 206, 102)
            }
        }
        NamedColor::Blue | NamedColor::DimBlue => {
            if light {
                rgb(35, 98, 205)
            } else {
                rgb(104, 168, 255)
            }
        }
        NamedColor::BrightBlue => {
            if light {
                rgb(25, 84, 184)
            } else {
                rgb(146, 194, 255)
            }
        }
        NamedColor::Magenta | NamedColor::DimMagenta => {
            if light {
                rgb(152, 58, 178)
            } else {
                rgb(212, 138, 255)
            }
        }
        NamedColor::BrightMagenta => {
            if light {
                rgb(134, 42, 160)
            } else {
                rgb(232, 172, 255)
            }
        }
        NamedColor::Cyan | NamedColor::DimCyan => {
            if light {
                rgb(18, 132, 148)
            } else {
                rgb(94, 214, 226)
            }
        }
        NamedColor::BrightCyan => {
            if light {
                rgb(12, 114, 132)
            } else {
                rgb(142, 232, 240)
            }
        }
        NamedColor::White | NamedColor::DimWhite => p.text,
        NamedColor::BrightWhite => {
            if light {
                rgb(12, 14, 18)
            } else {
                rgb(255, 255, 255)
            }
        }
    }
}

fn resolve_indexed_color(idx: u8, p: SeltPalette) -> Color {
    match idx {
        0 => resolve_named_color(NamedColor::Black, p),
        1 => resolve_named_color(NamedColor::Red, p),
        2 => resolve_named_color(NamedColor::Green, p),
        3 => resolve_named_color(NamedColor::Yellow, p),
        4 => resolve_named_color(NamedColor::Blue, p),
        5 => resolve_named_color(NamedColor::Magenta, p),
        6 => resolve_named_color(NamedColor::Cyan, p),
        7 => resolve_named_color(NamedColor::White, p),
        8 => resolve_named_color(NamedColor::BrightBlack, p),
        9 => resolve_named_color(NamedColor::BrightRed, p),
        10 => resolve_named_color(NamedColor::BrightGreen, p),
        11 => resolve_named_color(NamedColor::BrightYellow, p),
        12 => resolve_named_color(NamedColor::BrightBlue, p),
        13 => resolve_named_color(NamedColor::BrightMagenta, p),
        14 => resolve_named_color(NamedColor::BrightCyan, p),
        15 => resolve_named_color(NamedColor::BrightWhite, p),
        16..=231 => {
            const CUBE: [u8; 6] = [0, 95, 135, 175, 215, 255];
            let c = idx - 16;
            let r = CUBE[usize::from(c / 36)];
            let g = CUBE[usize::from((c % 36) / 6)];
            let b = CUBE[usize::from(c % 6)];
            rgb(r, g, b)
        }
        232..=255 => {
            let level = 8 + (idx - 232) * 10;
            rgb(level, level, level)
        }
    }
}

fn resolve_color(color: AnsiColor, p: SeltPalette, is_fg: bool) -> Color {
    match color {
        AnsiColor::Named(named) => resolve_named_color(named, p),
        AnsiColor::Indexed(idx) => resolve_indexed_color(idx, p),
        AnsiColor::Spec(Rgb { r, g, b }) => {
            let _ = is_fg;
            rgb(r, g, b)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use selt_editor::kit::palette;
    use selt_shared::preferences::ThemeId;

    #[test]
    fn emulator_parses_ansi_colors_cursor_and_alt_screen() {
        let mut emu = TerminalEmulator::new(40, 10);
        emu.feed_bytes(b"\x1b[32mPASS\x1b[0m build\r\nnext");
        let snap = emu.snapshot(palette(ThemeId::Dark));
        assert_eq!(snap.lines[0].text, "PASS build");
        assert_eq!(snap.lines[1].text, "next");
        assert!(!snap.lines[0].spans.is_empty());
        assert_eq!(snap.cursor.map(|c| (c.row, c.col)), Some((1, 4)));

        // Alternate screen switch clears visible viewport without clobbering primary.
        emu.feed_bytes(b"\x1b[?1049h\x1b[2J\x1b[HALT");
        let alt_snap = emu.snapshot(palette(ThemeId::Dark));
        assert_eq!(alt_snap.lines[0].text, "ALT");

        emu.feed_bytes(b"\x1b[?1049l");
        let restored = emu.snapshot(palette(ThemeId::Dark));
        assert_eq!(restored.lines[0].text, "PASS build");
    }

    #[test]
    fn emulator_scrollback_and_search_find_matches() {
        let mut emu = TerminalEmulator::new(40, 4);
        for i in 0..20 {
            emu.feed_bytes(format!("line-{i:02} needle-alpha\r\n").as_bytes());
        }
        let matches = emu.search_visible_and_scrollback("line-02");
        assert_eq!(matches.len(), 1);
        assert!(matches[0].preview.contains("line-02 needle-alpha"));

        emu.scroll_lines(5);
        assert!(emu.display_offset() > 0);
        emu.scroll_to_bottom();
        assert_eq!(emu.display_offset(), 0);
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
