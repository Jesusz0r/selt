//! GFM pipe-table parser and width-aware Unicode box renderer for `selt-agent`'s TUI.

use crate::tui::selection::RenderedTranscriptLine;
use crate::tui::text::{
    format_inline_md, is_horizontal_rule, parse_fence_opener, visible_width, wrap_ansi_cols_inner,
};

const RESET: &str = "\x1b[0m";
const DIM: &str = "\x1b[90m";
const BOLD: &str = "\x1b[1m";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ColAlign {
    Left,
    Center,
    Right,
}

fn has_unescaped_pipe_outside_backticks(line: &str) -> bool {
    let chars: Vec<char> = line.chars().collect();
    let mut i = 0usize;
    let mut in_ticks = 0usize;
    while i < chars.len() {
        if in_ticks == 0 && chars[i] == '\\' && i + 1 < chars.len() {
            i += 2;
            continue;
        }
        if chars[i] == '`' {
            let run = chars[i..].iter().take_while(|&&c| c == '`').count();
            if in_ticks == 0 {
                in_ticks = run;
            } else if run == in_ticks {
                in_ticks = 0;
            }
            i += run;
            continue;
        }
        if chars[i] == '|' && in_ticks == 0 {
            return true;
        }
        i += 1;
    }
    false
}

/// Split a GFM table row on unescaped `|` outside backtick code spans.
/// Returns `(cells, had_outer_pipes)`.
fn split_table_cells(line: &str) -> Option<(Vec<String>, bool)> {
    let trimmed = line.trim();
    if trimmed.is_empty() || !has_unescaped_pipe_outside_backticks(trimmed) {
        return None;
    }
    let starts_pipe = trimmed.starts_with('|');
    let ends_pipe = {
        let chars: Vec<char> = trimmed.chars().collect();
        if chars.last() == Some(&'|') {
            let mut backslashes = 0usize;
            let mut j = chars.len().saturating_sub(1);
            while j > 0 && chars[j - 1] == '\\' {
                backslashes += 1;
                j -= 1;
            }
            backslashes.is_multiple_of(2)
        } else {
            false
        }
    };
    let had_outer_pipes = starts_pipe || ends_pipe;

    let chars: Vec<char> = trimmed.chars().collect();
    let mut cells: Vec<String> = Vec::new();
    let mut cur = String::new();
    let mut i = 0usize;
    let mut in_ticks = 0usize;

    while i < chars.len() {
        if chars[i] == '\\' && i + 1 < chars.len() && chars[i + 1] == '|' && in_ticks == 0 {
            cur.push('|');
            i += 2;
            continue;
        }
        if chars[i] == '\\' && i + 1 < chars.len() && chars[i + 1] == '\\' && in_ticks == 0 {
            cur.push('\\');
            cur.push('\\');
            i += 2;
            continue;
        }
        if chars[i] == '`' {
            let run = chars[i..].iter().take_while(|&&c| c == '`').count();
            if in_ticks == 0 {
                in_ticks = run;
            } else if run == in_ticks {
                in_ticks = 0;
            }
            for _ in 0..run {
                cur.push('`');
            }
            i += run;
            continue;
        }
        if chars[i] == '|' && in_ticks == 0 {
            cells.push(std::mem::take(&mut cur));
            i += 1;
            continue;
        }
        cur.push(chars[i]);
        i += 1;
    }
    cells.push(cur);

    if starts_pipe && cells.first().is_some_and(|c| c.trim().is_empty()) {
        cells.remove(0);
    }
    if ends_pipe && cells.last().is_some_and(|c| c.trim().is_empty()) {
        cells.pop();
    }
    if cells.is_empty() {
        return None;
    }
    Some((cells, had_outer_pipes))
}

fn parse_separator_row(
    line: &str,
    expected_cols: usize,
    header_outer_pipes: bool,
) -> Option<Vec<ColAlign>> {
    let (cells, sep_outer_pipes) = split_table_cells(line)?;
    if expected_cols == 0 || cells.len() != expected_cols {
        return None;
    }
    if expected_cols == 1 && !(header_outer_pipes && sep_outer_pipes) {
        return None;
    }
    let mut aligns = Vec::with_capacity(cells.len());
    for raw in cells {
        let t = raw.trim();
        if t.is_empty() {
            return None;
        }
        let left_colon = t.starts_with(':');
        let right_colon = t.ends_with(':') && t.len() > 1;
        let inner = t
            .strip_prefix(':')
            .unwrap_or(t)
            .strip_suffix(':')
            .unwrap_or_else(|| t.strip_prefix(':').unwrap_or(t));
        if inner.is_empty() || !inner.bytes().all(|b| b == b'-') {
            return None;
        }
        let align = match (left_colon, right_colon) {
            (true, true) => ColAlign::Center,
            (false, true) => ColAlign::Right,
            _ => ColAlign::Left,
        };
        aligns.push(align);
    }
    Some(aligns)
}

fn is_table_break_line(line: &str) -> bool {
    let trimmed = line.trim_start();
    if trimmed.trim().is_empty() {
        return true;
    }
    if parse_fence_opener(trimmed).is_some() || trimmed.starts_with('>') {
        return true;
    }
    let hashes = trimmed.bytes().take_while(|&b| b == b'#').count();
    if (1..=6).contains(&hashes) && trimmed.as_bytes().get(hashes) == Some(&b' ') {
        return true;
    }
    is_horizontal_rule(trimmed.trim_end())
}

fn wrap_cell_ansi(styled: &str, max_w: usize) -> Vec<String> {
    wrap_ansi_cols_inner(styled, max_w.max(1), false)
        .into_iter()
        .map(|(line, _)| line)
        .collect()
}

fn align_cell_line(line: &str, col_w: usize, align: ColAlign) -> String {
    let w = visible_width(line);
    let pad = col_w.saturating_sub(w);
    match align {
        ColAlign::Left => format!("{line}{}", " ".repeat(pad)),
        ColAlign::Right => format!("{}{line}", " ".repeat(pad)),
        ColAlign::Center => {
            let left = pad / 2;
            let right = pad - left;
            format!("{}{line}{}", " ".repeat(left), " ".repeat(right))
        }
    }
}

fn allocate_col_widths(natural: &[usize], available: usize) -> Vec<usize> {
    let total_nat: usize = natural.iter().sum();
    if total_nat <= available {
        return natural.to_vec();
    }

    let floor_per_col = (available / natural.len().max(1)).clamp(1, 6);
    let mut widths: Vec<usize> = natural.iter().map(|&n| n.min(floor_per_col)).collect();
    let floor_sum: usize = widths.iter().sum();
    if floor_sum >= available {
        return widths;
    }

    let mut remaining = available - floor_sum;
    loop {
        let deficit_indices: Vec<usize> = widths
            .iter()
            .enumerate()
            .filter(|&(idx, &w)| w < natural[idx])
            .map(|(idx, _)| idx)
            .collect();
        if deficit_indices.is_empty() || remaining == 0 {
            break;
        }
        let total_deficit: usize = deficit_indices
            .iter()
            .map(|&i| natural[i] - widths[i])
            .sum();
        let mut granted_any = false;
        let snapshot_rem = remaining;
        for &i in &deficit_indices {
            if remaining == 0 {
                break;
            }
            let need = natural[i] - widths[i];
            let share = ((snapshot_rem as u128 * need as u128) / total_deficit as u128) as usize;
            let add = share.min(need).min(remaining);
            if add > 0 {
                widths[i] += add;
                remaining -= add;
                granted_any = true;
            }
        }
        if !granted_any {
            // Distribute rounding leftovers one cell at a time to columns still under natural width.
            for &i in &deficit_indices {
                if remaining == 0 {
                    break;
                }
                if widths[i] < natural[i] {
                    widths[i] += 1;
                    remaining -= 1;
                }
            }
        }
    }
    widths
}

fn format_header_cell(raw: &str) -> String {
    let styled = format_inline_md(raw.trim());
    let bolded = styled.replace(RESET, &format!("{RESET}{BOLD}"));
    format!("{BOLD}{bolded}{RESET}")
}

fn render_horizontal_border(widths: &[usize], left: char, mid: char, right: char) -> String {
    let mut out = String::new();
    out.push_str(DIM);
    out.push(left);
    for (idx, &w) in widths.iter().enumerate() {
        for _ in 0..(w + 2) {
            out.push('─');
        }
        out.push(if idx + 1 == widths.len() { right } else { mid });
    }
    out.push_str(RESET);
    out
}

fn render_stacked_cards(
    headers: &[String],
    rows: &[Vec<String>],
    limit: usize,
) -> Vec<RenderedTranscriptLine> {
    let mut out = Vec::new();
    let rule = format!("{DIM}{}{RESET}", "─".repeat(limit.clamp(4, 32)));
    if rows.is_empty() {
        let joined = headers.join(&format!("{DIM} · {RESET}"));
        for wrapped in wrap_cell_ansi(&joined, limit) {
            out.push(RenderedTranscriptLine::hard(wrapped));
        }
        return out;
    }
    for (row_idx, row) in rows.iter().enumerate() {
        if row_idx > 0 {
            out.push(RenderedTranscriptLine::hard(rule.clone()));
        }
        for (col_idx, cell) in row.iter().enumerate() {
            let hdr = headers.get(col_idx).map(String::as_str).unwrap_or("");
            let line = format!("{hdr}{DIM}:{RESET} {cell}");
            for wrapped in wrap_cell_ansi(&line, limit) {
                out.push(RenderedTranscriptLine::hard(wrapped));
            }
        }
    }
    out
}

fn push_table_row(
    out: &mut Vec<RenderedTranscriptLine>,
    cells: &[String],
    widths: &[usize],
    aligns: &[ColAlign],
) {
    let wrapped_cols: Vec<Vec<String>> = cells
        .iter()
        .enumerate()
        .map(|(i, cell)| wrap_cell_ansi(cell, widths[i]))
        .collect();
    let row_height = wrapped_cols.iter().map(Vec::len).max().unwrap_or(1);
    for line_idx in 0..row_height {
        let mut row_str = String::new();
        row_str.push_str(DIM);
        row_str.push('│');
        row_str.push_str(RESET);
        for (col_idx, col_lines) in wrapped_cols.iter().enumerate() {
            let piece = col_lines.get(line_idx).map(String::as_str).unwrap_or("");
            let aligned = align_cell_line(piece, widths[col_idx], aligns[col_idx]);
            row_str.push(' ');
            row_str.push_str(&aligned);
            row_str.push(' ');
            row_str.push_str(DIM);
            row_str.push('│');
            row_str.push_str(RESET);
        }
        out.push(RenderedTranscriptLine::hard(row_str));
    }
}

/// Attempt to parse and render a GFM pipe table starting at `lines[0]`.
/// Returns `Some((consumed_line_count, rendered_lines))` when a valid header + separator exist.
pub(super) fn try_render_markdown_table(
    lines: &[&str],
    limit: usize,
) -> Option<(usize, Vec<RenderedTranscriptLine>)> {
    if lines.len() < 2 {
        return None;
    }
    let (header_raw, header_outer_pipes) = split_table_cells(lines[0])?;
    let col_count = header_raw.len();
    let aligns = parse_separator_row(lines[1], col_count, header_outer_pipes)?;

    let mut consumed = 2usize;
    let mut body_raw: Vec<Vec<String>> = Vec::new();
    while consumed < lines.len() {
        let candidate = lines[consumed];
        if is_table_break_line(candidate) || !has_unescaped_pipe_outside_backticks(candidate) {
            break;
        }
        let Some((mut cells, _)) = split_table_cells(candidate) else {
            break;
        };
        cells.resize(col_count, String::new());
        body_raw.push(cells);
        consumed += 1;
    }

    let headers: Vec<String> = header_raw.iter().map(|h| format_header_cell(h)).collect();
    let body: Vec<Vec<String>> = body_raw
        .iter()
        .map(|row| row.iter().map(|c| format_inline_md(c.trim())).collect())
        .collect();

    let overhead = 3 * col_count + 1;
    if limit < overhead + col_count * 4 {
        return Some((consumed, render_stacked_cards(&headers, &body, limit)));
    }

    let mut natural = vec![1usize; col_count];
    for (i, h) in headers.iter().enumerate() {
        natural[i] = natural[i].max(visible_width(h));
    }
    for row in &body {
        for (i, c) in row.iter().enumerate() {
            natural[i] = natural[i].max(visible_width(c));
        }
    }

    let available = limit - overhead;
    let widths = allocate_col_widths(&natural, available);

    let mut out = Vec::with_capacity(body.len() + 4);
    out.push(RenderedTranscriptLine::hard(render_horizontal_border(
        &widths, '┌', '┬', '┐',
    )));
    push_table_row(&mut out, &headers, &widths, &aligns);
    if !body.is_empty() {
        out.push(RenderedTranscriptLine::hard(render_horizontal_border(
            &widths, '├', '┼', '┤',
        )));
        for row in &body {
            push_table_row(&mut out, row, &widths, &aligns);
        }
    }
    out.push(RenderedTranscriptLine::hard(render_horizontal_border(
        &widths, '└', '┴', '┘',
    )));

    Some((consumed, out))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::selection::strip_ansi;

    const SPANISH_TABLE: &str = "\
| Situación | Comportamiento |
|---|---|
| Timeout de una escritura semántica | Resultado desconocido |
| Respuesta HTTP 5xx de escritura | Resultado desconocido |
| Respuesta vacía o incompleta | No asumir confirmación |
| Resultado truncado de escritura | No asumir confirmación |
| Indicaciones ambiguas de reintento | Evitar reintento automático |
| Reserva pendiente | Conservar estado pendiente |
| Cancelación rechazada explícitamente | Conservar el rechazo |
| Error lógico oculto por responsePick | Devolver un error seguro |";

    #[test]
    fn renders_user_spanish_table_at_wide_medium_and_narrow_widths() {
        let raw: Vec<&str> = SPANISH_TABLE.lines().collect();

        // Wide viewport: crisp single-line box rows.
        let (used_w, wide) = try_render_markdown_table(&raw, 90).expect("table parsed");
        assert_eq!(used_w, raw.len());
        assert!(wide.iter().all(|l| visible_width(&l.text) <= 90));
        let wide_plain = strip_ansi(
            &wide
                .iter()
                .map(|l| l.text.as_str())
                .collect::<Vec<_>>()
                .join("\n"),
        );
        assert!(wide_plain.contains('┌') && wide_plain.contains('┬') && wide_plain.contains('┐'));
        assert!(wide_plain.contains('├') && wide_plain.contains('┼') && wide_plain.contains('┤'));
        assert!(wide_plain.contains('└') && wide_plain.contains('┴') && wide_plain.contains('┘'));
        assert!(wide_plain.contains("Situación"));
        assert!(wide_plain.contains("Comportamiento"));
        assert!(wide_plain.contains("Devolver un error seguro"));

        // Medium viewport: wraps cells cleanly while preserving exact box borders.
        let (used_m, medium) = try_render_markdown_table(&raw, 50).expect("medium table");
        assert_eq!(used_m, raw.len());
        assert!(medium.iter().all(|l| visible_width(&l.text) <= 50));
        let med_plain = strip_ansi(
            &medium
                .iter()
                .map(|l| l.text.as_str())
                .collect::<Vec<_>>()
                .join("\n"),
        );
        assert!(med_plain.contains("Resultado"));
        assert!(med_plain.contains("desconocido"));
        assert!(med_plain.contains('│'));

        // Ultra-narrow viewport: falls back cleanly to stacked key-value cards.
        let (used_n, narrow) = try_render_markdown_table(&raw, 14).expect("narrow table");
        assert_eq!(used_n, raw.len());
        assert!(narrow.iter().all(|l| visible_width(&l.text) <= 14));
        let nar_plain = strip_ansi(
            &narrow
                .iter()
                .map(|l| l.text.as_str())
                .collect::<Vec<_>>()
                .join("\n"),
        );
        assert!(!nar_plain.contains('┌'));
        assert!(nar_plain.contains("Situación"));
    }

    #[test]
    fn supports_alignments_inline_md_osc8_links_and_escaped_pipes() {
        let md = "\
| Col | Cen | Num |
|:---|:---:|---:|
| `a|b` \\| c | **ok** | 42 |
| [Plan](docs/a.md) | hi | 7 |";
        let raw: Vec<&str> = md.lines().collect();
        let (used, lines) = try_render_markdown_table(&raw, 80).expect("table");
        assert_eq!(used, 4);
        assert!(lines.iter().all(|l| visible_width(&l.text) <= 80));
        let ansi_joined = lines
            .iter()
            .map(|l| l.text.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        let plain = strip_ansi(&ansi_joined);
        assert!(plain.contains("a|b | c"));
        assert!(ansi_joined.contains("file://selt.local/?target=docs%2Fa.md"));
        assert!(ansi_joined.contains(BOLD));
        // Right-aligned number `42` is preceded by spaces.
        assert!(plain.contains("  42 │"));
        // Center-aligned `hi` has padding on both sides.
        assert!(plain.contains(" hi  │"));
    }

    #[test]
    fn handles_cjk_emoji_streaming_header_and_rejects_non_tables() {
        let cjk = "| 項目 | 状態 |\n|---|---|\n| 日本語 | 🚀 OK |";
        let (_, lines) =
            try_render_markdown_table(&cjk.lines().collect::<Vec<_>>(), 60).expect("cjk table");
        assert!(lines.iter().all(|l| visible_width(&l.text) <= 60));

        // Streaming table with only header + separator.
        let hdr_only = "| A | B |\n|---|---|";
        let (used, hdr_lines) =
            try_render_markdown_table(&hdr_only.lines().collect::<Vec<_>>(), 40)
                .expect("header only");
        assert_eq!(used, 2);
        assert_eq!(hdr_lines.len(), 3);

        // Pipe lines without a separator row must not trigger table rendering.
        assert!(try_render_markdown_table(&["a | b", "c | d"], 80).is_none());
        // Single-column without outer pipes must not trigger table rendering.
        assert!(try_render_markdown_table(&["foo |", "---"], 80).is_none());
    }

    #[test]
    fn enforces_exact_boundary_width_and_backslash_inside_backticks() {
        // 3 wide columns at limit = 22 (overhead = 10, available = 12 == col_count * 4).
        let boundary = "\
| AlphaHeader | BetaHeader | GammaHeader |
|---|---|---|
| one two three | four five six | seven eight |";
        let raw: Vec<&str> = boundary.lines().collect();
        let (used, lines) = try_render_markdown_table(&raw, 22).expect("boundary table");
        assert_eq!(used, 3);
        for line in &lines {
            assert!(
                visible_width(&line.text) <= 22,
                "row exceeded 22 cols: {}",
                strip_ansi(&line.text)
            );
            let plain = strip_ansi(&line.text);
            assert!(
                plain.ends_with('┐')
                    || plain.ends_with('┤')
                    || plain.ends_with('┘')
                    || plain.ends_with('│'),
                "unexpected border ending: {plain:?}"
            );
        }

        // Backslash immediately before closing backtick must not swallow the pipe after it.
        let win_path = "| Path | OK |\n|---|---|\n| `C:\\` | yes |";
        let raw_win: Vec<&str> = win_path.lines().collect();
        let (used_win, win_lines) =
            try_render_markdown_table(&raw_win, 40).expect("backslash in backticks table");
        assert_eq!(used_win, 3);
        let win_plain = strip_ansi(
            &win_lines
                .iter()
                .map(|l| l.text.as_str())
                .collect::<Vec<_>>()
                .join("\n"),
        );
        assert!(win_plain.contains("C:\\"));
        assert!(win_plain.contains("yes"));
    }
}
