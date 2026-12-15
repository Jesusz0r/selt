//! Deterministic synchronized ANSI frame renderer (`v0.1.80:agent-core/tui/layout.ts` + `app.ts`).
//!
//! Vertical hierarchy (1:1 `v0.1.80`):
//! 1. Transcript viewport (top, sanitized markdown + OSC 8 links + foldable tool/thinking cards)
//! 2. Rounded composer box (`╭─…─╮`, wrapped multiline rows with `│ … │`, `╰─…─╯`, `!` bash tint)
//! 3. Dropdown picker / choice list (below composer, inverse highlight)
//! 4. Single horizontal separator (`─`)
//! 5. Single-row bottom status bar (`▸ selt · Selt agent-core · …`)
//! 6. Real hardware cursor placed inside composer (`\x1b[<row>;<col>H\x1b[?25h`).

use crate::tui::composer::wrap_composer_with_cursor;
use crate::tui::state::{TranscriptEntry, TuiApp};
use crate::tui::text::{
    EMPTY_STATE_LINES, render_markdown_lines, sanitize_terminal_text, truncate_ansi_line,
    truncate_middle, visible_width, wrap_plain_cols,
};

const SYNC_BEGIN: &str = "\x1b[?2026h\x1b[?25l";
const SYNC_END: &str = "\x1b[?2026l";
const CLEAR_EOL: &str = "\x1b[K";
const RESET: &str = "\x1b[0m";
const DIM: &str = "\x1b[90m";
const BLUE_BOLD: &str = "\x1b[1;34m";
const SELECT_HL: &str = "\x1b[7;34m";
const GREEN: &str = "\x1b[32m";
const RED: &str = "\x1b[31m";
const CYAN: &str = "\x1b[36m";
const THINK_STYLE: &str = "\x1b[3;90m";
const TOOL_BG_OK: &str = "\x1b[48;5;17m";
const TOOL_BG_ERR: &str = "\x1b[48;5;52m";
const BASH_BOX_STYLE: &str = "\x1b[1;38;5;229;48;5;58m";
const SPIN_FRAMES: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
const COMPOSER_PLACEHOLDER: &str = "Type a task…  @ files  ·  / commands  ·  ! bash";
const MAX_COMPOSER_ROWS: usize = 6;

/// Render the full TUI screen with exact height `rows` and real hardware cursor placement.
pub fn render_frame(app: &TuiApp, cols: usize, rows: usize) -> String {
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

    let horiz = "─".repeat(w.saturating_sub(2));
    let box_top = format!("{border_style}╭{horiz}╮{RESET}");
    let box_bot = format!("{border_style}╰{horiz}╯{RESET}");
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
    box_lines.push(box_top);
    for row in &composer_rows {
        let clipped = truncate_ansi_line(row, inner_w);
        let pad = " ".repeat(inner_w.saturating_sub(visible_width(&clipped)));
        if is_bang {
            box_lines.push(format!(
                "{border_style}│{RESET}{BASH_BOX_STYLE} {clipped}{BASH_BOX_STYLE}{pad} {RESET}{border_style}│{RESET}"
            ));
        } else {
            box_lines.push(format!(
                "{border_style}│{RESET} {clipped}{pad} {border_style}│{RESET}"
            ));
        }
    }
    box_lines.push(box_bot);

    // 3. Single-row bottom status bar (`v0.1.80:titleLine` + metrics).
    let sep = format!("{DIM}{}{RESET}", "─".repeat(w));
    let status_bar = build_status_bar(app, w);

    // 4. Compute exact transcript viewport height so total output is always exactly `h` rows.
    let chrome_rows = box_lines.len() + picker_lines.len() + 2; // +1 sep +1 status_bar
    let transcript_height = h.saturating_sub(chrome_rows).max(1);

    let mut transcript_lines = build_transcript_lines(app, w);
    if transcript_lines.is_empty() {
        for empty in EMPTY_STATE_LINES {
            transcript_lines.push(format!("{DIM}{empty}{RESET}"));
        }
    }

    let total = transcript_lines.len();
    let max_scroll = total.saturating_sub(transcript_height);
    let scroll = if app.follow {
        0
    } else {
        app.scroll_lines.min(max_scroll)
    };
    let end = total.saturating_sub(scroll);
    let start = end.saturating_sub(transcript_height);
    let visible = &transcript_lines[start..end];

    let mut screen = String::with_capacity(4096);
    screen.push_str(SYNC_BEGIN);
    screen.push_str("\x1b[H");
    let mut rendered_rows = 0usize;
    let push_bounded = |out: &mut String, text: &str, count: &mut usize, is_last: bool| {
        let clipped = truncate_ansi_line(text, w);
        out.push_str(&clipped);
        out.push_str(RESET);
        out.push_str(CLEAR_EOL);
        if !is_last {
            out.push_str("\r\n");
        }
        *count += 1;
    };

    for line in visible {
        if rendered_rows + chrome_rows >= h {
            break;
        }
        push_bounded(&mut screen, line, &mut rendered_rows, false);
    }
    while rendered_rows < transcript_height && rendered_rows + chrome_rows < h {
        push_bounded(&mut screen, "", &mut rendered_rows, false);
    }

    let composer_top_row_1based = rendered_rows + 1;
    for bl in &box_lines {
        if rendered_rows + 1 >= h {
            break;
        }
        push_bounded(&mut screen, bl, &mut rendered_rows, false);
    }
    for pl in &picker_lines {
        if rendered_rows + 2 >= h {
            break;
        }
        push_bounded(&mut screen, pl, &mut rendered_rows, false);
    }
    if rendered_rows + 1 < h {
        push_bounded(&mut screen, &sep, &mut rendered_rows, false);
    }
    while rendered_rows + 1 < h {
        push_bounded(&mut screen, "", &mut rendered_rows, false);
    }
    push_bounded(&mut screen, &status_bar, &mut rendered_rows, true);

    if show_cursor {
        let img_offset = usize::from(!app.attached_images.is_empty());
        let cur_row = (composer_top_row_1based + 1 + img_offset + cursor_rel_row).min(h);
        let cur_col = (3 + cursor_rel_col).min(w.saturating_sub(1).max(1));
        screen.push_str(&format!("\x1b[{cur_row};{cur_col}H\x1b[?25h"));
    }
    screen.push_str(SYNC_END);
    screen
}

fn build_status_bar(app: &TuiApp, w: usize) -> String {
    let prov = app.provider.map(|p| p.as_str()).unwrap_or("no-provider");
    let spin = if app.busy {
        format!("{} ", SPIN_FRAMES[app.spin_tick % SPIN_FRAMES.len()])
    } else {
        String::new()
    };
    let model_max = w.saturating_sub(56).clamp(14, 30);
    let model_ref = truncate_middle(&format!("{prov}/{}", app.model), model_max);
    let plan = if app.plan_mode { " [PLAN]" } else { "" };
    let queue = if app.queued_prompts.is_empty() {
        String::new()
    } else {
        format!(" [queued:{}]", app.queued_prompts.len())
    };
    let subs = if app.active_subagents > 0 {
        format!(" [{} sub]", app.active_subagents)
    } else {
        String::new()
    };
    let cache = app
        .cache_share
        .map(|s| format!(" · cache:{:.0}%", s * 100.0))
        .unwrap_or_default();
    let ctx_pct = if app.context_window > 0 && app.estimated_context_tokens > 0 {
        format!(
            " · ctx:{:.0}%",
            ((app.estimated_context_tokens as f64 / app.context_window as f64) * 100.0).min(100.0)
        )
    } else {
        String::new()
    };
    let think_part = if app.thinking_visible {
        String::new()
    } else {
        " · thinking (off)".to_string()
    };
    let cost_part = app
        .last_call_cost_usd
        .map(|usd| {
            if usd >= 0.01 {
                format!(" · ${usd:.3}")
            } else {
                format!(" · ${usd:.4}")
            }
        })
        .unwrap_or_default();
    let perm_part = match app.permission_mode {
        selt_shared::permissions::AgentPermissionMode::Ask => "",
        selt_shared::permissions::AgentPermissionMode::Dangerous => " · perm:dangerous",
        selt_shared::permissions::AgentPermissionMode::Always => " · perm:always",
    };
    format!(
        " {BLUE_BOLD}▸{RESET} {DIM}Selt agent-core · {spin}{model_ref} · {}{plan}{subs}{queue}{cache}{ctx_pct}{cost_part}{think_part}{perm_part}{RESET}",
        app.effort.as_str(),
    )
}

fn build_transcript_lines(app: &TuiApp, width: usize) -> Vec<String> {
    let mut lines = Vec::new();
    let wrap_w = width.saturating_sub(4).max(16);
    for entry in &app.entries {
        match entry {
            TranscriptEntry::User { text } => {
                let clean = sanitize_terminal_text(text);
                for (i, line) in wrap_plain_cols(&clean, wrap_w).into_iter().enumerate() {
                    if i == 0 {
                        lines.push(format!("{BLUE_BOLD}you>{RESET} {line}"));
                    } else {
                        lines.push(format!("     {line}"));
                    }
                }
            }
            TranscriptEntry::Thinking {
                entry_id,
                text,
                expanded,
                ..
            } => {
                if !app.thinking_visible {
                    continue;
                }
                let glyph = if *expanded { "▾" } else { "▸" };
                let chars = text.chars().count();
                let header = format!("{glyph} thinking ({chars} chars)");
                lines.push(format!(
                    "{THINK_STYLE}\x1b]8;;selt-transcript://{entry_id}\x07{header}\x1b]8;;\x07{RESET}"
                ));
                if *expanded {
                    let clean = sanitize_terminal_text(text);
                    for line in wrap_plain_cols(&clean, wrap_w) {
                        lines.push(format!("  {THINK_STYLE}{line}{RESET}"));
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
                let glyph = if *expanded { "▾" } else { "▸" };
                let color = if *ok { GREEN } else { RED };
                let bg = if *ok { TOOL_BG_OK } else { TOOL_BG_ERR };
                let path_part = path
                    .as_deref()
                    .map(|p| format!(" {}", sanitize_terminal_text(p)))
                    .unwrap_or_default();
                let preview =
                    truncate_middle(&sanitize_terminal_text(output).replace('\n', " "), 44);
                let title = format!("{glyph} ◆ {name}{path_part}");
                lines.push(format!(
                    "{bg}{color}\x1b]8;;selt-transcript://{entry_id}\x07{title}\x1b]8;;\x07{RESET}{bg} {DIM}({preview}){RESET}"
                ));
                if *expanded {
                    let clean = sanitize_terminal_text(output);
                    for line in wrap_plain_cols(&clean, wrap_w) {
                        lines.push(format!("  {DIM}{line}{RESET}"));
                    }
                }
            }
            TranscriptEntry::Assistant { text } => {
                lines.extend(render_markdown_lines(text, width.saturating_sub(2).max(16)));
            }
            TranscriptEntry::Meter { text } => {
                lines.push(format!("{DIM}{}{RESET}", sanitize_terminal_text(text)));
            }
            TranscriptEntry::System { text, is_error } => {
                let col = if *is_error { RED } else { CYAN };
                let clean = sanitize_terminal_text(text);
                for line in wrap_plain_cols(&clean, wrap_w) {
                    lines.push(format!("{col}{line}{RESET}"));
                }
            }
        }
    }
    lines
}
