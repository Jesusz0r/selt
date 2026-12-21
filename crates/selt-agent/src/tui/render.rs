//! Deterministic synchronized ANSI frame renderer (`v0.1.80:agent-core/tui/layout.ts` + `app.ts`).
//!
//! Vertical hierarchy:
//! 1. Transcript viewport (top, sanitized markdown + OSC 8 links + foldable tool/thinking cards)
//! 2. Hairline flat composer (`───` top & bottom rules, ` › ` prompt lead, `!` bash tint)
//! 3. Dropdown picker / choice list (below composer, inverse highlight)
//! 4. Single-row bottom status bar (`▸ selt  ·  <provider>/<model> · <effort>  ·  perm <mode>`)
//! 5. Real underline hardware cursor placed inside composer (`\x1b[4 q\x1b[<row>;<col>H\x1b[?25h`).

use std::borrow::Cow;
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash as _, Hasher as _};

use crate::tui::composer::wrap_composer_with_cursor;
use crate::tui::selection::{
    RenderedTranscriptLine, TranscriptViewportMeta, highlight_ansi_range, selection_range_on_line,
    strip_ansi,
};
use crate::tui::state::{SessionMessageDirection, TranscriptEntry, TuiApp};
use crate::tui::text::{
    EMPTY_STATE_LINES, render_markdown_lines_with_meta, sanitize_terminal_text, truncate_ansi_line,
    truncate_middle, visible_width, wrap_ansi_cols_with_meta, wrap_plain_cols,
};

const SYNC_BEGIN: &str = "\x1b[?2026h\x1b[?25l";
const SYNC_END: &str = "\x1b[?2026l";
const CURSOR_UNDERLINE: &str = "\x1b[4 q";
const CLEAR_EOL: &str = "\x1b[K";
const RESET: &str = "\x1b[0m";
const DIM: &str = "\x1b[90m";
const AMBER_BOLD: &str = "\x1b[1;33m";
const BLUE_BOLD: &str = "\x1b[1;34m";
const SELECT_HL: &str = "\x1b[7;34m";
const GREEN: &str = "\x1b[32m";
const YELLOW: &str = "\x1b[33m";
const RED: &str = "\x1b[31m";
const CYAN: &str = "\x1b[36m";
const THINK_STYLE: &str = "\x1b[3;90m";
const USER_BG: &str = "\x1b[48;5;16m";
const TOOL_BG_OK: &str = "\x1b[48;5;17m";
const TOOL_BG_ERR: &str = "\x1b[48;5;52m";
const BASH_BOX_STYLE: &str = "\x1b[1;38;5;229;48;5;58m";
const SPIN_FRAMES: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
const COMPOSER_PLACEHOLDER: &str = "Type a task…  @ files  ·  / commands  ·  ! bash";
const MAX_COMPOSER_ROWS: usize = 6;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct EntryCacheKey {
    kind: u8,
    entry_id: u64,
    text_len: usize,
    hash_a: u64,
    hash_b: u64,
    flag_a: bool,
    flag_b: bool,
    leading_gap: bool,
}

struct CachedEntryLines {
    key: EntryCacheKey,
    lines: Vec<RenderedTranscriptLine>,
}

/// Per-entry wrapped line cache avoiding full transcript re-rendering on streaming deltas,
/// spinner ticks, and composer keystrokes.
#[derive(Default)]
pub(crate) struct TranscriptRenderCache {
    width: usize,
    thinking_visible: bool,
    entries: Vec<CachedEntryLines>,
}

impl TranscriptRenderCache {
    pub(crate) fn drain_front(&mut self, count: usize) -> usize {
        let n = count.min(self.entries.len());
        if n > 0 {
            let dropped_lines: usize = self.entries[..n].iter().map(|c| c.lines.len()).sum();
            self.entries.drain(..n);
            dropped_lines
        } else {
            0
        }
    }

    pub(crate) fn sync(
        &mut self,
        entries: &[TranscriptEntry],
        width: usize,
        thinking_visible: bool,
    ) -> usize {
        if self.width != width || self.thinking_visible != thinking_visible {
            self.width = width;
            self.thinking_visible = thinking_visible;
            self.entries.clear();
        }
        if self.entries.len() > entries.len() {
            self.entries.truncate(entries.len());
        }
        let mut total = 0usize;
        let mut prev_visible_kind: Option<u8> = None;
        let mut prev_visible_expanded = false;
        for (idx, entry) in entries.iter().enumerate() {
            let kind = entry_kind_code(entry);
            let visible = entry_is_visible(entry, thinking_visible);
            let leading_gap =
                visible && needs_leading_gap(prev_visible_kind, prev_visible_expanded, kind);
            let key = entry_cache_key(entry, leading_gap);
            let hit = self.entries.get(idx).is_some_and(|c| c.key == key);
            if !hit {
                let rendered = render_single_entry(entry, width, thinking_visible, leading_gap);
                let item = CachedEntryLines {
                    key,
                    lines: rendered,
                };
                if idx < self.entries.len() {
                    self.entries[idx] = item;
                } else {
                    self.entries.push(item);
                }
            }
            if visible {
                prev_visible_kind = Some(kind);
                prev_visible_expanded = entry_is_expanded(entry);
            }
            total += self.entries[idx].lines.len();
        }
        total
    }

    pub(crate) fn entry_line_span(&self, entry_idx: usize) -> Option<(usize, usize, usize)> {
        let cached = self.entries.get(entry_idx)?;
        if cached.lines.is_empty() {
            return None;
        }
        let start_line: usize = self.entries[..entry_idx]
            .iter()
            .map(|c| c.lines.len())
            .sum();
        let header_line = start_line + usize::from(cached.key.leading_gap);
        let end_line = start_line + cached.lines.len();
        Some((start_line, header_line, end_line))
    }

    fn collect_range(&self, start: usize, end: usize) -> Vec<String> {
        if start >= end {
            return Vec::new();
        }
        let mut out = Vec::with_capacity(end - start);
        let mut offset = 0usize;
        for cached in &self.entries {
            let len = cached.lines.len();
            let entry_end = offset + len;
            if entry_end <= start {
                offset = entry_end;
                continue;
            }
            if offset >= end {
                break;
            }
            let local_start = start.saturating_sub(offset);
            let local_end = end.saturating_sub(offset).min(len);
            out.extend(
                cached.lines[local_start..local_end]
                    .iter()
                    .map(|l| l.text.clone()),
            );
            offset = entry_end;
        }
        out
    }

    fn collect_all_with_meta(&self) -> Vec<RenderedTranscriptLine> {
        let total: usize = self.entries.iter().map(|c| c.lines.len()).sum();
        let mut out = Vec::with_capacity(total);
        for cached in &self.entries {
            out.extend_from_slice(&cached.lines);
        }
        out
    }
}

fn fnv1a_update(mut h: u64, bytes: &[u8]) -> u64 {
    for &b in bytes {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}

/// Full-content dual 64-bit hash so `TranscriptRenderCache` keys never collide on
/// identical head/mid/tail slices or across `cap_transcript()` shifts.
fn full_str_hashes(s: &str) -> (u64, u64) {
    let bytes = s.as_bytes();
    let mut h1 = DefaultHasher::new();
    bytes.len().hash(&mut h1);
    bytes.hash(&mut h1);
    let h2 = fnv1a_update(0xcbf29ce484222325, bytes);
    (h1.finish(), h2)
}

fn entry_kind_code(entry: &TranscriptEntry) -> u8 {
    match entry {
        TranscriptEntry::User { .. } => 0,
        TranscriptEntry::Thinking { .. } => 1,
        TranscriptEntry::Tool { .. } => 2,
        TranscriptEntry::Assistant { .. } => 3,
        TranscriptEntry::System { .. } => 4,
        TranscriptEntry::SessionMessage { .. } => 5,
    }
}

fn entry_is_visible(entry: &TranscriptEntry, thinking_visible: bool) -> bool {
    match entry {
        TranscriptEntry::Thinking { text, .. } => thinking_visible && !text.is_empty(),
        TranscriptEntry::Assistant { text } => !text.is_empty(),
        _ => true,
    }
}

fn entry_is_expanded(entry: &TranscriptEntry) -> bool {
    match entry {
        TranscriptEntry::Thinking { expanded, .. }
        | TranscriptEntry::Tool { expanded, .. }
        | TranscriptEntry::SessionMessage { expanded, .. } => *expanded,
        _ => false,
    }
}

fn needs_leading_gap(prev_kind: Option<u8>, prev_expanded: bool, curr_kind: u8) -> bool {
    let Some(prev) = prev_kind else {
        return false;
    };
    if prev_expanded && matches!(prev, 1 | 2 | 5) {
        return true;
    }
    matches!(
        (prev, curr_kind),
        (_, 0) | (0, _) | (1 | 2 | 5, 3) | (3, 1 | 2 | 4 | 5)
    )
}

fn entry_cache_key(entry: &TranscriptEntry, leading_gap: bool) -> EntryCacheKey {
    match entry {
        TranscriptEntry::User { text } => {
            let (hash_a, hash_b) = full_str_hashes(text);
            EntryCacheKey {
                kind: 0,
                entry_id: 0,
                text_len: text.len(),
                hash_a,
                hash_b,
                flag_a: false,
                flag_b: false,
                leading_gap,
            }
        }
        TranscriptEntry::Thinking {
            entry_id,
            text,
            expanded,
            ..
        } => {
            let (hash_a, hash_b) = full_str_hashes(text);
            EntryCacheKey {
                kind: 1,
                entry_id: *entry_id,
                text_len: text.len(),
                hash_a,
                hash_b,
                flag_a: *expanded,
                flag_b: false,
                leading_gap,
            }
        }
        TranscriptEntry::Tool {
            entry_id,
            name,
            path,
            output,
            ok,
            expanded,
            ..
        } => {
            let mut h1 = DefaultHasher::new();
            name.hash(&mut h1);
            path.hash(&mut h1);
            output.hash(&mut h1);
            let mut h2 = 0xcbf29ce484222325u64;
            h2 = fnv1a_update(h2, &(name.len() as u64).to_le_bytes());
            h2 = fnv1a_update(h2, name.as_bytes());
            if let Some(p) = path {
                h2 = fnv1a_update(h2, &[1]);
                h2 = fnv1a_update(h2, &(p.len() as u64).to_le_bytes());
                h2 = fnv1a_update(h2, p.as_bytes());
            } else {
                h2 = fnv1a_update(h2, &[0]);
            }
            h2 = fnv1a_update(h2, &(output.len() as u64).to_le_bytes());
            h2 = fnv1a_update(h2, output.as_bytes());
            EntryCacheKey {
                kind: 2,
                entry_id: *entry_id,
                text_len: output.len(),
                hash_a: h1.finish(),
                hash_b: h2,
                flag_a: *expanded,
                flag_b: *ok,
                leading_gap,
            }
        }
        TranscriptEntry::SessionMessage {
            entry_id,
            direction,
            header,
            body,
            expanded,
        } => {
            let mut h1 = DefaultHasher::new();
            header.hash(&mut h1);
            body.hash(&mut h1);
            let mut h2 = 0xcbf29ce484222325u64;
            h2 = fnv1a_update(h2, &(header.len() as u64).to_le_bytes());
            h2 = fnv1a_update(h2, header.as_bytes());
            h2 = fnv1a_update(h2, &(body.len() as u64).to_le_bytes());
            h2 = fnv1a_update(h2, body.as_bytes());
            EntryCacheKey {
                kind: 5,
                entry_id: *entry_id,
                text_len: body.len(),
                hash_a: h1.finish(),
                hash_b: h2,
                flag_a: *expanded,
                flag_b: matches!(direction, SessionMessageDirection::Outgoing),
                leading_gap,
            }
        }
        TranscriptEntry::Assistant { text } => {
            let (hash_a, hash_b) = full_str_hashes(text);
            EntryCacheKey {
                kind: 3,
                entry_id: 0,
                text_len: text.len(),
                hash_a,
                hash_b,
                flag_a: false,
                flag_b: false,
                leading_gap,
            }
        }
        TranscriptEntry::System { text, is_error } => {
            let (hash_a, hash_b) = full_str_hashes(text);
            EntryCacheKey {
                kind: 4,
                entry_id: 0,
                text_len: text.len(),
                hash_a,
                hash_b,
                flag_a: *is_error,
                flag_b: false,
                leading_gap,
            }
        }
    }
}

/// Previous rendered screen rows for ANSI row-diffing in interactive TTY loops.
#[derive(Debug, Default)]
pub struct ScreenDiffState {
    cols: usize,
    rows: Vec<String>,
    cursor: Option<(usize, usize)>,
    force_full: bool,
}

impl ScreenDiffState {
    pub fn invalidate(&mut self) {
        self.force_full = true;
    }
}

struct RenderedScreen {
    rows: Vec<String>,
    cursor: Option<(usize, usize)>,
}

fn render_screen_rows(app: &TuiApp, cols: usize, rows: usize) -> RenderedScreen {
    let w = cols.max(24);
    let h = rows.max(8);

    // 1. Build dropdown overlay rows (choice list OR slash/@file picker, below composer).
    let mut picker_lines: Vec<String> = Vec::new();
    if let Some(choice) = &app.choice {
        let total = choice.items.len();
        if total > 0 {
            let max_rows = h.saturating_sub(10).clamp(2, 10);
            let sel = choice.selected.min(total - 1);
            let start = sel
                .saturating_sub(max_rows / 2)
                .min(total.saturating_sub(max_rows));
            let end = (start + max_rows).min(total);
            for (offset, item) in choice.items[start..end].iter().enumerate() {
                let i = start + offset;
                let marker = if i == sel { "▸" } else { " " };
                let body = format!(
                    " {marker} {:<24} {}",
                    sanitize_terminal_text(&item.label),
                    sanitize_terminal_text(&item.description)
                );
                if i == sel {
                    picker_lines.push(format!("{SELECT_HL}{body}"));
                } else {
                    picker_lines.push(format!("{DIM}{body}{RESET}"));
                }
            }
        }
    } else {
        let matches = app.matching_slash();
        if !matches.is_empty() {
            let max_rows = h.saturating_sub(10).clamp(2, 10);
            let sel = app.slash_index.min(matches.len() - 1);
            if matches.len() > 1 {
                picker_lines.push(format!(
                    "{DIM} {}/{} · ↑↓ navigate · Enter select · Esc close{RESET}",
                    sel + 1,
                    matches.len()
                ));
            }
            let start = sel
                .saturating_sub(max_rows / 2)
                .min(matches.len().saturating_sub(max_rows));
            let end = (start + max_rows).min(matches.len());
            let name_w = matches[start..end]
                .iter()
                .map(|m| visible_width(&m.name))
                .max()
                .unwrap_or(14)
                .clamp(14, 34);
            for (offset, cmd) in matches[start..end].iter().enumerate() {
                let i = start + offset;
                let marker = if i == sel { "▸" } else { " " };
                let safe_name = sanitize_terminal_text(&cmd.name);
                let safe_desc = sanitize_terminal_text(&cmd.description);
                if i == sel {
                    picker_lines.push(format!(
                        "{SELECT_HL} {marker} {:<name_w$} {}",
                        safe_name, safe_desc
                    ));
                } else {
                    picker_lines.push(format!(
                        " {CYAN}{marker} {:<name_w$}{RESET} {DIM}{}{RESET}",
                        safe_name, safe_desc
                    ));
                }
            }
        }
    }

    // 2. Build bordered multiline composer box.
    let inner_w = w.saturating_sub(4).max(10);
    let is_bang = app.choice.is_none()
        && app.secret_prompt_for.is_none()
        && app.composer.trim_start().starts_with('!');
    let border_style = if is_bang { BASH_BOX_STYLE } else { DIM };

    let (composer_rows, cursor_rel_row, cursor_rel_col, show_cursor) =
        if let Some(choice) = &app.choice {
            let prompt_clean = sanitize_terminal_text(&choice.prompt);
            let wrapped = wrap_plain_cols(&prompt_clean, inner_w);
            let styled: Vec<String> = wrapped
                .into_iter()
                .take(MAX_COMPOSER_ROWS)
                .map(|l| format!("{BLUE_BOLD}{l}{RESET}"))
                .collect();
            (styled, 0usize, 0usize, false)
        } else if let Some(rs) = &app.reverse_search {
            let matched = app.current_reverse_match().unwrap_or("(no match)");
            let line = format!(
                "{CYAN}(reverse-i-search) `{}`:{RESET} {}",
                sanitize_terminal_text(&rs.query),
                sanitize_terminal_text(matched)
            );
            (vec![line], 0usize, 0usize, false)
        } else {
            let prefix = if app.secret_prompt_for.is_some() {
                "key> "
            } else {
                ""
            };
            let display = app.composer_display();
            if display.is_empty() && app.secret_prompt_for.is_none() {
                (
                    vec![format!("{DIM}{COMPOSER_PLACEHOLDER}{RESET}")],
                    0usize,
                    0usize,
                    true,
                )
            } else {
                let eff_cursor = if app.secret_prompt_for.is_some() {
                    display.chars().count()
                } else {
                    app.cursor_chars
                };
                let full_text = format!("{prefix}{display}");
                let (all_rows, c_row, c_col) =
                    wrap_composer_with_cursor(&full_text, eff_cursor + prefix.len(), inner_w);
                let visible_cap = MAX_COMPOSER_ROWS.min(h.saturating_sub(6).max(1));
                let win_end = (c_row + 1).max(visible_cap).min(all_rows.len());
                let win_start = win_end.saturating_sub(visible_cap);
                let slice: Vec<String> = all_rows[win_start..win_end]
                    .iter()
                    .map(|r| {
                        if is_bang {
                            format!("{BASH_BOX_STYLE}{r}{RESET}")
                        } else {
                            r.clone()
                        }
                    })
                    .collect();
                (
                    slice,
                    c_row.saturating_sub(win_start),
                    c_col.min(inner_w),
                    true,
                )
            }
        };

    let rule = format!("{border_style}{}{RESET}", "─".repeat(w));
    let mut box_lines = Vec::with_capacity(composer_rows.len() + 3);
    if !app.attached_images.is_empty() {
        let chips: Vec<String> = app
            .attached_images
            .iter()
            .map(|img| sanitize_terminal_text(&img.chip_label()))
            .collect();
        box_lines.push(format!(
            " {CYAN}📎 {}{RESET} {DIM}(Backspace removes){RESET}",
            chips.join(" ")
        ));
    }
    box_lines.push(rule.clone());
    for (row_idx, row) in composer_rows.iter().enumerate() {
        let clipped = truncate_ansi_line(row, inner_w);
        let pad = " ".repeat(inner_w.saturating_sub(visible_width(&clipped)));
        let lead = if row_idx == 0 {
            format!(" {AMBER_BOLD}›{RESET} ")
        } else {
            "   ".to_string()
        };
        if is_bang {
            box_lines.push(format!(
                "{lead}{BASH_BOX_STYLE}{clipped}{BASH_BOX_STYLE}{pad}{RESET}"
            ));
        } else {
            box_lines.push(format!("{lead}{clipped}{pad}"));
        }
    }
    box_lines.push(rule);

    // 3. Compute exact transcript viewport height so total output is always exactly `h` rows.
    // +1 status_bar row.
    let chrome_rows = box_lines.len() + picker_lines.len() + 1;
    let transcript_height = h.saturating_sub(chrome_rows).max(1);

    let (total, start, visible) = {
        let mut cache = app.render_cache.borrow_mut();
        let entry_total = cache.sync(&app.entries, w, app.thinking_visible);
        if entry_total == 0 {
            let empty_lines: Vec<String> = EMPTY_STATE_LINES
                .iter()
                .map(|empty| format!("{DIM}{empty}{RESET}"))
                .collect();
            let t = empty_lines.len();
            let max_top = t.saturating_sub(transcript_height);
            app.follow.set(true);
            app.scroll_top.set(max_top);
            let start = max_top;
            let end = (start + transcript_height).min(t);
            (t, start, empty_lines[start..end].to_vec())
        } else {
            let max_top = entry_total.saturating_sub(transcript_height);
            let start = if app.follow.get() {
                app.scroll_top.set(max_top);
                max_top
            } else {
                let cur = app.scroll_top.get();
                if cur >= max_top {
                    app.follow.set(true);
                    app.scroll_top.set(max_top);
                    max_top
                } else {
                    cur
                }
            };
            let end = (start + transcript_height).min(entry_total);
            (entry_total, start, cache.collect_range(start, end))
        }
    };

    let max_scroll = total.saturating_sub(transcript_height);
    let scroll = if app.follow.get() {
        0
    } else {
        max_scroll.saturating_sub(start)
    };
    app.transcript_viewport.set(TranscriptViewportMeta {
        width: w,
        start,
        height: transcript_height,
        total,
    });

    // 4. Single-row bottom status bar (`v0.1.80:titleLine`), with context % and scroll indicator.
    let status_bar = build_status_bar(app, w, scroll);

    let mut out_rows: Vec<String> = Vec::with_capacity(h);

    for (rel_idx, line) in visible.iter().enumerate() {
        if out_rows.len() + chrome_rows >= h {
            break;
        }
        let abs_idx = start + rel_idx;
        let display_line: Cow<'_, str> = if let Some(sel) = app.transcript_selection
            && sel.width == w
            && !sel.is_empty()
        {
            let plain = strip_ansi(line);
            if let Some((sc, ec)) = selection_range_on_line(&sel, abs_idx, &plain) {
                Cow::Owned(highlight_ansi_range(line, sc, ec))
            } else {
                Cow::Borrowed(line.as_str())
            }
        } else {
            Cow::Borrowed(line.as_str())
        };
        out_rows.push(truncate_ansi_line(&display_line, w));
    }
    while out_rows.len() < transcript_height && out_rows.len() + chrome_rows < h {
        out_rows.push(String::new());
    }

    let composer_top_row_1based = out_rows.len() + 1;
    for bl in &box_lines {
        if out_rows.len() + 1 >= h {
            break;
        }
        out_rows.push(truncate_ansi_line(bl, w));
    }
    for pl in &picker_lines {
        if out_rows.len() + 1 >= h {
            break;
        }
        out_rows.push(truncate_ansi_line(pl, w));
    }
    while out_rows.len() + 1 < h {
        out_rows.push(String::new());
    }
    out_rows.push(truncate_ansi_line(&status_bar, w));

    let cursor = if show_cursor {
        let img_offset = usize::from(!app.attached_images.is_empty());
        let cur_row = (composer_top_row_1based + 1 + img_offset + cursor_rel_row).min(h);
        let cur_col = (4 + cursor_rel_col).min(w.saturating_sub(1).max(1));
        Some((cur_row, cur_col))
    } else {
        None
    };

    RenderedScreen {
        rows: out_rows,
        cursor,
    }
}

fn emit_cursor(out: &mut String, cursor: Option<(usize, usize)>) {
    if let Some((cur_row, cur_col)) = cursor {
        out.push_str(&format!(
            "{CURSOR_UNDERLINE}\x1b[{cur_row};{cur_col}H\x1b[?25h"
        ));
    }
}

fn emit_full_screen(screen: &RenderedScreen) -> String {
    let mut out = String::with_capacity(4096);
    out.push_str(SYNC_BEGIN);
    out.push_str("\x1b[H");
    let last_idx = screen.rows.len().saturating_sub(1);
    for (idx, row) in screen.rows.iter().enumerate() {
        out.push_str(row);
        out.push_str(RESET);
        out.push_str(CLEAR_EOL);
        if idx != last_idx {
            out.push_str("\r\n");
        }
    }
    emit_cursor(&mut out, screen.cursor);
    out.push_str(SYNC_END);
    out
}

/// Render the full TUI screen with exact height `rows` and real hardware cursor placement.
pub fn render_frame(app: &TuiApp, cols: usize, rows: usize) -> String {
    let screen = render_screen_rows(app, cols, rows);
    emit_full_screen(&screen)
}

/// Render only changed rows relative to `prev`, emitting an empty string when nothing changed.
pub fn render_frame_diff(
    app: &TuiApp,
    cols: usize,
    rows: usize,
    prev: &mut ScreenDiffState,
) -> String {
    let screen = render_screen_rows(app, cols, rows);
    let w = cols.max(24);
    if prev.force_full || prev.cols != w || prev.rows.len() != screen.rows.len() {
        let full = emit_full_screen(&screen);
        prev.cols = w;
        prev.rows = screen.rows;
        prev.cursor = screen.cursor;
        prev.force_full = false;
        return full;
    }

    let mut changed: Vec<usize> = Vec::new();
    for (idx, row) in screen.rows.iter().enumerate() {
        if prev.rows[idx] != *row {
            changed.push(idx);
        }
    }
    if changed.is_empty() && prev.cursor == screen.cursor {
        return String::new();
    }

    let mut out = String::with_capacity(changed.len() * 128 + 64);
    out.push_str(SYNC_BEGIN);
    for idx in changed {
        let row_1based = idx + 1;
        out.push_str(&format!("\x1b[{row_1based};1H"));
        out.push_str(&screen.rows[idx]);
        out.push_str(RESET);
        out.push_str(CLEAR_EOL);
        prev.rows[idx] = screen.rows[idx].clone();
    }
    emit_cursor(&mut out, screen.cursor);
    out.push_str(SYNC_END);
    prev.cursor = screen.cursor;
    out
}

fn build_status_bar(app: &TuiApp, w: usize, scroll_up: usize) -> String {
    let prov = app.provider.map(|p| p.as_str()).unwrap_or("no-provider");
    let spin = if app.busy {
        format!("{} ", SPIN_FRAMES[app.spin_tick % SPIN_FRAMES.len()])
    } else {
        String::new()
    };
    let perm_label = format!("perm {}", app.permission_mode.as_str());
    let mut extras: Vec<String> = vec![perm_label];
    if app.estimated_context_tokens > 0 && app.context_window > 0 {
        let pct = ((app.estimated_context_tokens as f64 / app.context_window as f64) * 100.0)
            .round()
            .clamp(0.0, 999.0) as u64;
        extras.push(format!("ctx {pct}%"));
    }
    if !app.follow.get() && scroll_up > 0 {
        extras.push(format!("↑{scroll_up}"));
    }
    if app.plan_mode {
        extras.push("plan".to_string());
    }
    if !app.attached_images.is_empty() {
        extras.push(format!("{} img", app.attached_images.len()));
    }
    if app.active_subagents > 0 {
        extras.push(format!("{} sub", app.active_subagents));
    }
    if !app.queued_prompts.is_empty() {
        extras.push(format!("queued {}", app.queued_prompts.len()));
    }
    if !app.thinking_visible {
        extras.push("thinking (off)".to_string());
    }
    if let Some(cost) = app.last_call_cost_usd
        && cost.is_finite()
        && cost > 0.0
    {
        extras.push(format!("${cost:.3}"));
    }
    let sep = "  ·  ";
    let sep_w = visible_width(sep);
    let model_suffix = format!(" · {}", app.effort.as_str());
    let fixed_cells = 1
        + visible_width("▸ selt")
        + sep_w
        + visible_width(&model_suffix)
        + extras
            .iter()
            .map(|e| sep_w + visible_width(e))
            .sum::<usize>()
        + 1;
    let model_max = w.saturating_sub(fixed_cells).max(12);
    let model_ref = truncate_middle(&format!("{spin}{prov}/{}", app.model), model_max);
    let mut parts = vec![format!("{model_ref}{model_suffix}")];
    parts.extend(extras);
    format!(
        " {AMBER_BOLD}▸{RESET} {DIM}selt{sep}{}{RESET}",
        parts.join(sep)
    )
}

fn render_single_entry(
    entry: &TranscriptEntry,
    width: usize,
    thinking_visible: bool,
    leading_gap: bool,
) -> Vec<RenderedTranscriptLine> {
    let mut lines: Vec<RenderedTranscriptLine> = Vec::new();
    let wrap_w = width.saturating_sub(4).max(16);
    match entry {
        TranscriptEntry::User { text } => {
            if leading_gap {
                lines.push(RenderedTranscriptLine::hard(String::new()));
            }
            let card_w = width.max(20);
            let body_w = card_w.saturating_sub(3).max(16);
            let header_pad = " ".repeat(card_w.saturating_sub(2 + visible_width("You")));
            lines.push(RenderedTranscriptLine::hard(format!(
                "{USER_BG}{BLUE_BOLD}▎ You{RESET}{USER_BG}{header_pad}{RESET}"
            )));
            let clean = sanitize_terminal_text(text);
            for raw_line in clean.split('\n') {
                for (idx, (line, wrap_kind)) in wrap_ansi_cols_with_meta(raw_line, body_w)
                    .into_iter()
                    .enumerate()
                {
                    let pad = " ".repeat(card_w.saturating_sub(2 + visible_width(&line)));
                    lines.push(RenderedTranscriptLine {
                        text: format!("{USER_BG}{BLUE_BOLD}▎{RESET}{USER_BG} {line}{pad}{RESET}"),
                        wrap_kind,
                        continuation_prefix_cols: if idx > 0 { 2 } else { 0 },
                    });
                }
            }
        }
        TranscriptEntry::Thinking {
            entry_id,
            text,
            expanded,
            ..
        } => {
            if !thinking_visible || text.is_empty() {
                return lines;
            }
            if leading_gap {
                lines.push(RenderedTranscriptLine::hard(String::new()));
            }
            let glyph = if *expanded { "▾" } else { "▸" };
            let chars = text.chars().count();
            let header = format!("{glyph} thinking ({chars} chars)");
            lines.push(RenderedTranscriptLine::hard(format!(
                "{THINK_STYLE}\x1b]8;;selt-transcript://{entry_id}\x07{header}\x1b]8;;\x07{RESET}"
            )));
            if *expanded {
                let clean = sanitize_terminal_text(text);
                for line in wrap_plain_cols(&clean, wrap_w) {
                    lines.push(RenderedTranscriptLine::hard(format!(
                        "  {THINK_STYLE}{line}{RESET}"
                    )));
                }
            }
        }
        TranscriptEntry::Tool {
            entry_id,
            name,
            path,
            output,
            ok,
            expanded,
            ..
        } => {
            if leading_gap {
                lines.push(RenderedTranscriptLine::hard(String::new()));
            }
            let glyph = if *expanded { "▾" } else { "▸" };
            let color = if *ok { GREEN } else { RED };
            let bg = if *ok { TOOL_BG_OK } else { TOOL_BG_ERR };
            let path_part = path
                .as_deref()
                .map(|p| format!(" {}", sanitize_terminal_text(p)))
                .unwrap_or_default();
            let preview = truncate_middle(&sanitize_terminal_text(output).replace('\n', " "), 44);
            let title = format!("{glyph} ◆ {name}{path_part}");
            lines.push(RenderedTranscriptLine::hard(format!(
                "{bg}{color}\x1b]8;;selt-transcript://{entry_id}\x07{title}\x1b]8;;\x07{RESET}{bg} {DIM}({preview}){RESET}"
            )));
            if *expanded {
                let clean = sanitize_terminal_text(output);
                for line in wrap_plain_cols(&clean, wrap_w) {
                    lines.push(RenderedTranscriptLine::hard(format!(
                        "  {DIM}{line}{RESET}"
                    )));
                }
            }
        }
        TranscriptEntry::SessionMessage {
            entry_id,
            direction,
            header,
            body,
            expanded,
        } => {
            if leading_gap {
                lines.push(RenderedTranscriptLine::hard(String::new()));
            }
            let (arrow, color) = match direction {
                SessionMessageDirection::Incoming => ("←", CYAN),
                SessionMessageDirection::Outgoing => ("→", YELLOW),
            };
            let glyph = if *expanded { "▾" } else { "▸" };
            let clean_header = sanitize_terminal_text(header);
            if !*expanded && !body.is_empty() {
                let preview = truncate_middle(&sanitize_terminal_text(body).replace('\n', " "), 64);
                lines.push(RenderedTranscriptLine::hard(format!(
                    "{color}\x1b]8;;selt-transcript://{entry_id}\x07{glyph} {arrow} {clean_header}{RESET} {DIM}({preview}){RESET}\x1b]8;;\x07"
                )));
            } else {
                lines.push(RenderedTranscriptLine::hard(format!(
                    "{color}\x1b]8;;selt-transcript://{entry_id}\x07{glyph} {arrow} {clean_header}\x1b]8;;\x07{RESET}"
                )));
                if *expanded && !body.is_empty() {
                    let clean_body = sanitize_terminal_text(body);
                    for line in wrap_plain_cols(&clean_body, wrap_w) {
                        lines.push(RenderedTranscriptLine::hard(format!(
                            "  {DIM}│{RESET} {line}"
                        )));
                    }
                }
            }
        }
        TranscriptEntry::Assistant { text } => {
            if text.is_empty() {
                return lines;
            }
            if leading_gap {
                lines.push(RenderedTranscriptLine::hard(String::new()));
            }
            lines.extend(render_markdown_lines_with_meta(
                text,
                width.saturating_sub(2).max(16),
            ));
        }
        TranscriptEntry::System { text, is_error } => {
            if leading_gap {
                lines.push(RenderedTranscriptLine::hard(String::new()));
            }
            let col = if *is_error { RED } else { CYAN };
            let clean = sanitize_terminal_text(text);
            for line in wrap_plain_cols(&clean, wrap_w) {
                lines.push(RenderedTranscriptLine::hard(format!("{col}{line}{RESET}")));
            }
        }
    }
    lines
}

pub(crate) fn build_transcript_lines_with_meta(
    app: &TuiApp,
    width: usize,
) -> Vec<RenderedTranscriptLine> {
    let mut cache = app.render_cache.borrow_mut();
    cache.sync(&app.entries, width, app.thinking_visible);
    cache.collect_all_with_meta()
}

pub(crate) fn build_transcript_lines(app: &TuiApp, width: usize) -> Vec<String> {
    build_transcript_lines_with_meta(app, width)
        .into_iter()
        .map(|l| l.text)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::front_matter::{FrontMatterDiagnostics, InstructionLoad};
    use crate::models::EffortLevel;
    use crate::tui::state::TuiSessionConfig;
    use selt_shared::permissions::AgentPermissionMode;
    use std::path::PathBuf;

    #[test]
    fn transcript_render_cache_never_collides_on_same_head_mid_tail_after_shift() {
        let mut app = TuiApp::new(TuiSessionConfig {
            provider: None,
            model: "test-model".to_string(),
            cwd: PathBuf::from("."),
            effort: EffortLevel::Medium,
            context_window: 100_000,
            permission_mode: AgentPermissionMode::Ask,
            plan_mode: false,
            diagnostics: FrontMatterDiagnostics {
                skills_discovered: 0,
                skills_omitted: 0,
                scan_capped: false,
                user_instructions: InstructionLoad::NotLoaded,
                project_instructions: InstructionLoad::NotLoaded,
            },
            skills: Vec::new(),
        });
        let head = "H".repeat(32);
        let mid = "M".repeat(32);
        let tail = "T".repeat(32);
        let msg_a = format!("{head}AAAA{mid}XXXX{tail}");
        let msg_b = format!("{head}BBBB{mid}YYYY{tail}");
        assert_eq!(msg_a.len(), msg_b.len());

        app.entries.push(TranscriptEntry::Assistant { text: msg_a });
        app.entries.push(TranscriptEntry::Assistant { text: msg_b });

        let before = build_transcript_lines(&app, 120).join("\n");
        assert!(before.contains("AAAA"));
        assert!(before.contains("BBBB"));

        // Shift entries (as `cap_transcript()` does) without manually clearing the cache.
        app.entries.remove(0);
        let after = build_transcript_lines(&app, 120).join("\n");
        assert!(
            !after.contains("AAAA"),
            "stale cache hit returned old entry"
        );
        assert!(after.contains("BBBB"));
        assert!(after.contains("YYYY"));
    }

    #[test]
    fn user_turns_render_as_distinct_cards_with_turn_spacing() {
        let mut app = TuiApp::new(TuiSessionConfig {
            provider: None,
            model: "test-model".to_string(),
            cwd: PathBuf::from("."),
            effort: EffortLevel::Medium,
            context_window: 100_000,
            permission_mode: AgentPermissionMode::Ask,
            plan_mode: false,
            diagnostics: FrontMatterDiagnostics {
                skills_discovered: 0,
                skills_omitted: 0,
                scan_capped: false,
                user_instructions: InstructionLoad::NotLoaded,
                project_instructions: InstructionLoad::NotLoaded,
            },
            skills: Vec::new(),
        });
        app.thinking_visible = false;
        app.entries.push(TranscriptEntry::User {
            text: "First prompt".to_string(),
        });
        app.entries.push(TranscriptEntry::Thinking {
            entry_id: 1,
            text: "hidden thought".to_string(),
            expanded: false,
            manual_override: false,
            streaming: false,
        });
        app.entries.push(TranscriptEntry::Assistant {
            text: "First reply".to_string(),
        });
        app.entries.push(TranscriptEntry::User {
            text: "Second prompt".to_string(),
        });
        app.entries.push(TranscriptEntry::Tool {
            entry_id: 2,
            call_id: None,
            name: "read_file".to_string(),
            path: Some("src/main.rs".to_string()),
            output: "ok".to_string(),
            ok: true,
            expanded: false,
        });
        app.entries.push(TranscriptEntry::Tool {
            entry_id: 3,
            call_id: None,
            name: "grep".to_string(),
            path: Some("src".to_string()),
            output: "ok".to_string(),
            ok: true,
            expanded: false,
        });
        app.entries.push(TranscriptEntry::Assistant {
            text: "Done".to_string(),
        });

        let width = 40;
        let lines = build_transcript_lines(&app, width);
        let plain: Vec<String> = lines.iter().map(|l| strip_ansi(l)).collect();

        // First user card has no leading blank line, uses USER_BG, and pads to full width.
        assert!(lines[0].contains(USER_BG));
        assert!(plain[0].starts_with("▎ You"));
        assert_eq!(visible_width(&plain[0]), width);
        assert!(lines[1].contains(USER_BG));
        assert!(plain[1].starts_with("▎ First prompt"));
        assert_eq!(visible_width(&plain[1]), width);

        // Hidden thinking between User and Assistant still leaves exactly 1 blank separator line.
        assert_eq!(plain[2], "");
        assert_eq!(plain[3], "First reply");

        // Second user card gets 1 blank separator line above it.
        assert_eq!(plain[4], "");
        assert!(lines[5].contains(USER_BG));
        assert!(plain[5].starts_with("▎ You"));
        assert!(plain[6].starts_with("▎ Second prompt"));

        // Blank line between User card and Tool stack; consecutive Tools stay stacked tightly.
        assert_eq!(plain[7], "");
        assert!(plain[8].contains("read_file"));
        assert!(plain[9].contains("grep"));

        // Blank line between Tool stack and Assistant reply.
        assert_eq!(plain[10], "");
        assert_eq!(plain[11], "Done");
    }

    #[test]
    fn copying_wrapped_user_and_assistant_paragraphs_preserves_paragraphs() {
        use crate::tui::selection::{
            TranscriptPos, TranscriptSelection, TranscriptSelectionMode,
            extract_selected_text_with_wraps,
        };

        let mut app = TuiApp::new(TuiSessionConfig {
            provider: None,
            model: "test-model".to_string(),
            cwd: PathBuf::from("."),
            effort: EffortLevel::Medium,
            context_window: 100_000,
            permission_mode: AgentPermissionMode::Ask,
            plan_mode: false,
            diagnostics: FrontMatterDiagnostics {
                skills_discovered: 0,
                skills_omitted: 0,
                scan_capped: false,
                user_instructions: InstructionLoad::NotLoaded,
                project_instructions: InstructionLoad::NotLoaded,
            },
            skills: Vec::new(),
        });
        app.entries.push(TranscriptEntry::User {
            text: "This is a user prompt that wraps onto two lines".to_string(),
        });
        app.entries.push(TranscriptEntry::Assistant {
            text: "This is an assistant reply that wraps nicely.\n\nSecond paragraph here."
                .to_string(),
        });

        let width = 32;
        let lines = build_transcript_lines_with_meta(&app, width);
        // Select user body lines (skip header row 0) through end of assistant reply.
        let sel_user = TranscriptSelection {
            anchor: TranscriptPos { line: 1, col: 2 },
            focus: TranscriptPos { line: 2, col: 32 },
            mode: TranscriptSelectionMode::Char,
            width,
        };
        assert_eq!(
            extract_selected_text_with_wraps(&lines, &sel_user).as_deref(),
            Some("This is a user prompt that wraps onto two lines")
        );

        let asst_start = lines
            .iter()
            .position(|l| l.text.contains("This is an assistant"))
            .unwrap();
        let sel_asst = TranscriptSelection {
            anchor: TranscriptPos {
                line: asst_start,
                col: 0,
            },
            focus: TranscriptPos {
                line: lines.len() - 1,
                col: width,
            },
            mode: TranscriptSelectionMode::Char,
            width,
        };
        assert_eq!(
            extract_selected_text_with_wraps(&lines, &sel_asst).as_deref(),
            Some("This is an assistant reply that wraps nicely.\n\nSecond paragraph here.")
        );
    }

    #[test]
    fn composer_renders_flat_hairline_prompt_with_underline_cursor() {
        let mut app = TuiApp::new(TuiSessionConfig {
            provider: None,
            model: "test-model".to_string(),
            cwd: PathBuf::from("."),
            effort: EffortLevel::Medium,
            context_window: 100_000,
            permission_mode: AgentPermissionMode::Ask,
            plan_mode: false,
            diagnostics: FrontMatterDiagnostics {
                skills_discovered: 0,
                skills_omitted: 0,
                scan_capped: false,
                user_instructions: InstructionLoad::NotLoaded,
                project_instructions: InstructionLoad::NotLoaded,
            },
            skills: Vec::new(),
        });
        let frame = render_frame(&app, 80, 16);
        let plain = strip_ansi(&frame);
        let rule = "─".repeat(80);
        assert!(plain.contains(&rule));
        assert!(plain.contains(" › "));
        assert!(!plain.contains('╭'));
        assert!(!plain.contains('╰'));
        assert!(frame.contains(CURSOR_UNDERLINE));
        assert!(frame.contains(";4H\x1b[?25h"));

        let screen = render_screen_rows(&app, 80, 16);
        let rule_indices: Vec<usize> = screen
            .rows
            .iter()
            .enumerate()
            .filter_map(|(i, r)| (strip_ansi(r) == rule).then_some(i))
            .collect();
        assert_eq!(
            rule_indices.len(),
            2,
            "composer must render both top and bottom hairline rules"
        );
        let prompt_idx = screen
            .rows
            .iter()
            .position(|r| strip_ansi(r).contains(" › "))
            .expect("prompt row");
        assert!(
            rule_indices[0] < prompt_idx && prompt_idx < rule_indices[1],
            "prompt row must sit between top and bottom hairline rules"
        );

        // Ensure slash-picker rows aren't clipped by an off-by-one margin below the composer.
        app.composer = "/".to_string();
        app.cursor_chars = 1;
        let picker_screen = render_screen_rows(&app, 80, 16);
        assert_eq!(picker_screen.rows.len(), 16);
        let picker_plain = strip_ansi(&picker_screen.rows.join("\n"));
        assert!(picker_plain.contains("/help"));
        assert!(!picker_plain.contains('╭'));
    }
}
