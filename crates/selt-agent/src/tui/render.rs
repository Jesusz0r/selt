//! Deterministic synchronized ANSI frame renderer for `TuiApp`.

use crate::tui::state::{TranscriptEntry, TuiApp};

const SYNC_BEGIN: &str = "\x1b[?2026h";
const SYNC_END: &str = "\x1b[?2026l";
const CLEAR_EOL: &str = "\x1b[K";
const RESET: &str = "\x1b[0m";
const DIM: &str = "\x1b[2m";
const BOLD: &str = "\x1b[1m";
const ACCENT: &str = "\x1b[38;2;245;176;65m";
const GREEN: &str = "\x1b[38;2;118;200;147m";
const RED: &str = "\x1b[38;2;229;115;115m";
const CYAN: &str = "\x1b[38;2;125;207;255m";
const SLATE: &str = "\x1b[38;2;148;163;184m";
const SPIN_FRAMES: [&str; 4] = ["|", "/", "-", "\\"];

/// Render the full TUI screen (two-row header, transcript, slash/choice overlay, composer, footer).
pub fn render_frame(app: &TuiApp, cols: usize, rows: usize) -> String {
    let w = cols.max(24);
    let h = rows.max(8);

    let prov = app
        .provider
        .map(|p| p.as_str())
        .unwrap_or("no-provider (/login)");
    let plan_badge = if app.plan_mode { " [PLAN]" } else { "" };
    let queue_badge = if app.queued_prompts.is_empty() {
        String::new()
    } else {
        format!(" [queued:{}]", app.queued_prompts.len())
    };
    let busy_badge = if app.busy {
        format!(
            " {} working",
            SPIN_FRAMES[app.spin_tick % SPIN_FRAMES.len()]
        )
    } else {
        String::new()
    };
    let row1 = format!(
        "{BOLD}{ACCENT}Selt agent-core{RESET}  {CYAN}{prov}/{}{RESET}  {SLATE}effort:{}{RESET}  {SLATE}perm:{:?}{RESET}{plan_badge}{queue_badge}{busy_badge}",
        app.model,
        app.effort.as_str(),
        app.permission_mode
    );

    let cache_str = app
        .cache_share
        .map(|s| format!("{:.0}%", s * 100.0))
        .unwrap_or_else(|| "--".to_string());
    let ctx_pct = if app.context_window > 0 {
        ((app.estimated_context_tokens as f64 / app.context_window as f64) * 100.0).min(100.0)
    } else {
        0.0
    };
    let row2 = format!(
        "{DIM}in:{}  out:{}  cache:{}  ctx:{:.0}%/{}k  cwd:{}{RESET}",
        app.tokens_in,
        app.tokens_out,
        cache_str,
        ctx_pct,
        app.context_window / 1000,
        truncate_chars(&app.cwd.display().to_string(), w.saturating_sub(52).max(16))
    );

    let sep = format!("{DIM}{}{RESET}", "-".repeat(w));

    // Overlay rows (inline choice picker or slash command dropdown).
    let mut overlay_lines: Vec<String> = Vec::new();
    if let Some(choice) = &app.choice {
        overlay_lines.push(format!("{ACCENT}{BOLD}{}{RESET}", choice.prompt));
        let total = choice.items.len();
        if total > 0 {
            let max_rows = 10usize;
            let sel = choice.selected.min(total - 1);
            let start = sel
                .saturating_sub(max_rows / 2)
                .min(total.saturating_sub(max_rows));
            let end = (start + max_rows).min(total);
            for (offset, item) in choice.items[start..end].iter().enumerate() {
                let i = start + offset;
                let marker = if i == sel { "▸" } else { " " };
                let hl = if i == sel { ACCENT } else { SLATE };
                overlay_lines.push(format!(
                    " {hl}{marker} {:<24}{RESET} {DIM}{}{RESET}",
                    item.label, item.description
                ));
            }
        }
    } else {
        let matches = app.matching_slash();
        if !matches.is_empty() {
            let max_rows = h.saturating_sub(8).clamp(3, 10);
            let sel = app.slash_index.min(matches.len() - 1);
            if matches.len() > 1 {
                overlay_lines.push(format!(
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
                .map(|m| m.name.len())
                .max()
                .unwrap_or(14)
                .clamp(14, 34);
            for (offset, cmd) in matches[start..end].iter().enumerate() {
                let i = start + offset;
                let marker = if i == sel { "▸" } else { " " };
                let hl = if i == sel { ACCENT } else { CYAN };
                overlay_lines.push(format!(
                    " {hl}{marker} {:<name_w$}{RESET} {DIM}{}{RESET}",
                    cmd.name, cmd.description
                ));
            }
        }
    }

    let prompt_prefix = if app.secret_prompt_for.is_some() {
        "key> "
    } else {
        "> "
    };
    let composer_text = app.composer_display();
    let input_line = format!(
        "{ACCENT}{prompt_prefix}{RESET}{}",
        truncate_chars(&composer_text, w.saturating_sub(prompt_prefix.len() + 1))
    );
    let footer = format!(
        "{DIM}Enter submit/fold · / commands · Ctrl+P models · Ctrl+H thinking ({}) · Ctrl+C cancel/quit{RESET}",
        if app.thinking_visible { "on" } else { "off" }
    );

    // Chrome rows: 2 header + 1 top sep + overlay + 1 bottom sep + 1 input + 1 footer.
    let fixed_rows = 6 + overlay_lines.len();
    let transcript_height = h.saturating_sub(fixed_rows).max(1);

    let mut transcript_lines = build_transcript_lines(app, w);
    if transcript_lines.is_empty() {
        transcript_lines.push(format!(
            "{DIM}Ready. Type a prompt, /help for commands, or /login to configure a provider.{RESET}"
        ));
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
    push_row(&mut screen, &truncate_ansi_preserving_line(&row1, w));
    push_row(&mut screen, &truncate_ansi_preserving_line(&row2, w));
    push_row(&mut screen, &sep);
    for line in visible {
        push_row(&mut screen, line);
    }
    for _ in visible.len()..transcript_height {
        push_row(&mut screen, "");
    }
    for ol in &overlay_lines {
        push_row(&mut screen, &truncate_ansi_preserving_line(ol, w));
    }
    push_row(&mut screen, &sep);
    push_row(&mut screen, &input_line);
    // Final footer row without trailing newline so terminal doesn't scroll.
    screen.push_str(&truncate_ansi_preserving_line(&footer, w));
    screen.push_str(CLEAR_EOL);
    screen.push_str(SYNC_END);
    screen
}

fn push_row(out: &mut String, text: &str) {
    out.push_str(text);
    out.push_str(CLEAR_EOL);
    out.push_str("\r\n");
}

fn build_transcript_lines(app: &TuiApp, width: usize) -> Vec<String> {
    let mut lines = Vec::new();
    let wrap_w = width.saturating_sub(4).max(16);
    for entry in &app.entries {
        match entry {
            TranscriptEntry::User { text } => {
                for (i, line) in wrap_plain(text, wrap_w).into_iter().enumerate() {
                    if i == 0 {
                        lines.push(format!("{ACCENT}{BOLD}you>{RESET} {line}"));
                    } else {
                        lines.push(format!("     {line}"));
                    }
                }
            }
            TranscriptEntry::Thinking { text, expanded, .. } => {
                if !app.thinking_visible {
                    continue;
                }
                let glyph = if *expanded { "▾" } else { "▸" };
                let chars = text.chars().count();
                lines.push(format!("{DIM}{glyph} thinking ({chars} chars){RESET}"));
                if *expanded {
                    for line in wrap_plain(text, wrap_w) {
                        lines.push(format!("  {DIM}{line}{RESET}"));
                    }
                }
            }
            TranscriptEntry::Tool {
                name,
                path,
                output,
                ok,
                expanded,
            } => {
                let glyph = if *expanded { "▾" } else { "▸" };
                let color = if *ok { GREEN } else { RED };
                let path_part = path.as_deref().map(|p| format!(" {p}")).unwrap_or_default();
                lines.push(format!(
                    "{color}{glyph} tool:{name}{path_part}{RESET} {DIM}({}){RESET}",
                    truncate_chars(output, 40)
                ));
                if *expanded {
                    for line in wrap_plain(output, wrap_w) {
                        lines.push(format!("  {SLATE}{line}{RESET}"));
                    }
                }
            }
            TranscriptEntry::Assistant { text } => {
                for line in wrap_plain(text, width.saturating_sub(1).max(16)) {
                    lines.push(line);
                }
            }
            TranscriptEntry::Meter { text } => {
                lines.push(format!("{DIM}{text}{RESET}"));
            }
            TranscriptEntry::System { text, is_error } => {
                let col = if *is_error { RED } else { CYAN };
                for line in wrap_plain(text, wrap_w) {
                    lines.push(format!("{col}{line}{RESET}"));
                }
            }
        }
    }
    lines
}

fn wrap_plain(text: &str, max_w: usize) -> Vec<String> {
    let mut out = Vec::new();
    for raw_line in text.lines() {
        if raw_line.is_empty() {
            out.push(String::new());
            continue;
        }
        let mut cur = String::new();
        let mut count = 0usize;
        for ch in raw_line.chars() {
            cur.push(ch);
            count += 1;
            if count >= max_w {
                out.push(std::mem::take(&mut cur));
                count = 0;
            }
        }
        if !cur.is_empty() {
            out.push(cur);
        }
    }
    if text.is_empty() {
        out.push(String::new());
    }
    out
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    if max_chars == 0 {
        return String::new();
    }
    let count = s.chars().count();
    if count <= max_chars {
        return s.to_string();
    }
    let keep = max_chars.saturating_sub(1);
    let mut out: String = s.chars().take(keep).collect();
    out.push('…');
    out
}

fn truncate_ansi_preserving_line(s: &str, _w: usize) -> String {
    s.to_string()
}
