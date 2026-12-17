//! Native Rune GPU view builder for `TerminalManager`.

use std::rc::Rc;

use alacritty_terminal::term::TermMode;
use alacritty_terminal::vte::ansi::CursorShape;
use rune::tok::{TextStyle, radius, space, type_};
use rune::{
    Color, Cursor, El, Icon, ImePurpose, KeyEvent, Phase, PointerPress, TextEdit, Tx, WheelEvent,
    col, el, icon, row, text,
};
use selt_editor::kit::{SeltPalette, code_font_family, palette};
use selt_runtime::activity::ActivityStatus;
use selt_shared::preferences::ThemeId;

use crate::find::find_overlay;
use crate::links::TerminalLinkTarget;
use crate::state::{TerminalManager, TerminalTabKind};
use crate::theme::terminal_theme;

pub type TerminalDragHook<S> = Rc<dyn Fn(&mut S, Phase, f32, f32, f32, f32, u32, bool, &mut Tx)>;
pub type TerminalMenuHook<S> = Rc<dyn Fn(&mut S, PointerPress, &mut Tx)>;
pub type TerminalTxHook<S> = Rc<dyn Fn(&mut S, &mut Tx)>;
pub type TerminalArgHook<S, A> = Rc<dyn Fn(&mut S, A, &mut Tx)>;
pub type TerminalMoveTabHook<S> = Rc<dyn Fn(&mut S, usize, usize, &mut Tx)>;
pub type TerminalWheelHook<S> = Rc<dyn Fn(&mut S, WheelEvent, &mut Tx) -> bool>;
pub type TerminalKeyHook<S> = Rc<dyn Fn(&mut S, &KeyEvent, &mut Tx) -> bool>;

#[derive(Clone)]
pub struct TerminalHooks<S: 'static> {
    pub get: Rc<dyn Fn(&S) -> &TerminalManager>,
    pub get_find_mut: Rc<dyn Fn(&mut S) -> &mut TextEdit>,
    pub has_project: Rc<dyn Fn(&S) -> bool>,
    pub on_new_tab: TerminalTxHook<S>,
    pub on_new_agent: TerminalTxHook<S>,
    pub on_new_shell: TerminalTxHook<S>,
    pub on_open_folder: TerminalTxHook<S>,
    pub on_activate_tab: TerminalArgHook<S, usize>,
    pub on_close_tab: TerminalArgHook<S, usize>,
    pub on_move_tab: TerminalMoveTabHook<S>,
    pub on_toggle_find: TerminalTxHook<S>,
    pub on_find_step: TerminalArgHook<S, i32>,
    pub on_jump_bottom: TerminalTxHook<S>,
    pub on_viewport_layout: TerminalArgHook<S, [f32; 4]>,
    pub on_wheel: TerminalWheelHook<S>,
    pub on_key: TerminalKeyHook<S>,
    pub on_paste: TerminalArgHook<S, String>,
    pub on_selection_drag: TerminalDragHook<S>,
    pub on_copy: TerminalTxHook<S>,
    pub on_select_all: TerminalTxHook<S>,
    pub on_open_link: TerminalArgHook<S, TerminalLinkTarget>,
    pub on_transcript_fold: TerminalArgHook<S, u64>,
    pub is_ime_active: Rc<dyn Fn(&S) -> bool>,
    pub is_drop_hover: Rc<dyn Fn(&S) -> bool>,
    pub on_drop_hover: TerminalArgHook<S, bool>,
    pub on_drop_files: TerminalArgHook<S, Vec<std::path::PathBuf>>,
    pub on_context_menu: TerminalMenuHook<S>,
    pub on_minimize: TerminalTxHook<S>,
}

static SELT_MARK: Icon = Icon {
    name: "selt-mark",
    view: 1024.0,
    body: r#"<path d="M300 316 L548 512 L338 678" fill="none" stroke="currentColor" stroke-width="76" stroke-linecap="round" stroke-linejoin="round"/><circle cx="300" cy="316" r="62" fill="currentColor"/><circle cx="300" cy="708" r="50" fill="none" stroke="currentColor" stroke-width="40"/><circle cx="548" cy="512" r="88" fill="currentColor"/><rect x="640" y="652" width="168" height="64" rx="14" fill="currentColor"/>"#,
};

fn kbd_chip(key_label: &str, p: SeltPalette) -> El {
    el().h(20.0)
        .px(6.0)
        .center()
        .radius(4.0)
        .fill(p.bg_raised)
        .border(1.0, p.border)
        .child(
            text(key_label)
                .font(TextStyle::new(10.5, 500.0).mono())
                .color(p.text_dim),
        )
}

fn empty_hint(keys: &[&str], label: &str, p: SeltPalette) -> El {
    let mut item = row().center_y().gap(4.0);
    for k in keys {
        item = item.child(kbd_chip(k, p));
    }
    item.child(
        text(label)
            .font(TextStyle::new(11.0, 400.0))
            .color(p.text_dim),
    )
}

fn empty_action_btn<S: 'static>(
    key: &'static str,
    label: &'static str,
    primary: bool,
    p: SeltPalette,
    on_press: TerminalTxHook<S>,
) -> El {
    el().key(key)
        .role("button")
        .label(label)
        .focusable(true)
        .h(32.0)
        .px(14.0)
        .center()
        .radius(7.0)
        .fill(if primary { p.accent } else { p.bg_raised })
        .hover(if primary { p.accent } else { p.bg_hover })
        .border(1.0, if primary { p.accent } else { p.border })
        .on_press(move |s: &mut S, tx: &mut Tx| on_press(s, tx))
        .child(
            text(label)
                .font(TextStyle::new(12.5, if primary { 600.0 } else { 500.0 }))
                .color(if primary { p.on_accent } else { p.text })
                .a11y_hidden(),
        )
}

fn empty_placeholder<S: 'static>(
    has_project: bool,
    p: SeltPalette,
    hooks: &TerminalHooks<S>,
) -> El {
    let mut actions = row()
        .gap(space::S2)
        .center_y()
        .child(empty_action_btn(
            "terminal-empty-agent",
            "New chat",
            true,
            p,
            hooks.on_new_agent.clone(),
        ))
        .child(empty_action_btn(
            "terminal-empty-shell",
            "Open shell",
            false,
            p,
            hooks.on_new_shell.clone(),
        ));
    if has_project {
        return col()
            .key("terminal-empty")
            .grow(1.0)
            .w_full()
            .center()
            .gap(10.0)
            .padding(space::S6)
            .child(
                text("No terminal open")
                    .font(TextStyle::new(15.0, 500.0))
                    .color(p.text),
            )
            .child(
                text("Start a chat or open a shell.")
                    .font(TextStyle::new(12.5, 400.0))
                    .color(p.text_dim),
            )
            .child(actions);
    }

    let mod_key = if cfg!(target_os = "macos") {
        "⌘"
    } else {
        "Ctrl+"
    };
    actions = actions.child(empty_action_btn(
        "terminal-empty-open-folder",
        "Open folder",
        false,
        p,
        hooks.on_open_folder.clone(),
    ));

    col()
        .key("terminal-empty")
        .grow(1.0)
        .w_full()
        .center()
        .gap(12.0)
        .padding(space::S6)
        .child(icon(&SELT_MARK, 46.0).color(p.accent).a11y_hidden())
        .child(text("Selt").font(TextStyle::new(24.0, 300.0)).color(p.text))
        .child(
            text("Start a chat right away, or open a folder to edit code beside the agent.")
                .font(TextStyle::new(12.5, 400.0))
                .color(p.text_dim),
        )
        .child(
            row()
                .center()
                .gap(12.0)
                .child(empty_hint(&[mod_key, "T"], "new chat", p))
                .child(empty_hint(&[mod_key, "O"], "open folder", p))
                .child(empty_hint(&["@"], "attach file", p))
                .child(empty_hint(&["/"], "commands", p)),
        )
        .child(actions)
        .child(
            text("Drop files onto the terminal to attach them · Drag the divider to resize panes")
                .font(TextStyle::new(11.0, 400.0))
                .color(p.text_dim),
        )
}

fn activity_color(status: ActivityStatus, p: SeltPalette) -> Color {
    match status {
        ActivityStatus::Working => p.accent,
        ActivityStatus::Blocked => p.yellow,
        ActivityStatus::Idle => p.green,
        ActivityStatus::Unknown => p.text_dim,
    }
}

fn truncate_tab_title(title: &str, max_chars: usize) -> String {
    let mut chars = title.chars();
    let collected: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{collected}…")
    } else {
        collected
    }
}

fn tab_shell_badge(kind: &TerminalTabKind) -> Option<String> {
    match kind {
        TerminalTabKind::Shell { program } if !program.is_empty() => std::path::Path::new(program)
            .file_name()
            .map(|n| n.to_string_lossy().to_ascii_uppercase())
            .filter(|s| !s.is_empty()),
        _ => None,
    }
}

fn tab_bar<S: 'static>(mgr: &TerminalManager, p: SeltPalette, hooks: &TerminalHooks<S>) -> El {
    let mono = TextStyle::new(11.5, 500.0).mono();
    let mut list = row().center_y().gap(4.0);

    let visible = mgr.visible_tab_indices();
    let tab_count = visible.len();
    for (vis_idx, &idx) in visible.iter().enumerate() {
        let tab = &mgr.tabs[idx];
        let is_active = mgr.active == Some(idx);
        let status = mgr.activity.status_for(&tab.id);
        let dot_color = activity_color(status, p);
        let on_activate = hooks.on_activate_tab.clone();
        let on_close = hooks.on_close_tab.clone();
        let on_move = hooks.on_move_tab.clone();
        let visible_map = visible.clone();

        let on_activate_press = hooks.on_activate_tab.clone();
        let row_item = row()
            .key(format!("terminal-tab-{vis_idx}"))
            .role("button")
            .label(format!("Terminal {}", tab.title))
            .checked(is_active)
            .focusable(true)
            .h(26.0)
            .pl(10.0)
            .pr(6.0)
            .center_y()
            .gap(6.0)
            .radius(7.0)
            .fill(if is_active {
                p.bg_raised
            } else {
                Color::TRANSPARENT
            })
            .hover(p.bg_hover)
            .border(
                1.0,
                if is_active {
                    p.border
                } else {
                    Color::TRANSPARENT
                },
            )
            .on_press(move |s: &mut S, tx: &mut Tx| on_activate_press(s, idx, tx))
            .on_drag(move |s: &mut S, drag, tx| {
                if drag.phase != Phase::Up || drag.cancelled() {
                    return;
                }
                if drag.dx.abs() >= 28.0 && tab_count > 1 {
                    let steps = (drag.dx / 96.0).round() as isize;
                    let steps = if steps == 0 {
                        if drag.dx > 0.0 { 1 } else { -1 }
                    } else {
                        steps
                    };
                    let target_vis =
                        (vis_idx as isize + steps).clamp(0, (tab_count - 1) as isize) as usize;
                    let target_idx = visible_map[target_vis];
                    if target_idx != idx {
                        on_move(s, idx, target_idx, tx);
                    }
                } else {
                    on_activate(s, idx, tx);
                }
            });
        let mut tab_el = row_item;
        if let Some(badge) = tab_shell_badge(&tab.kind) {
            tab_el = tab_el.child(
                el().h(16.0)
                    .px(5.0)
                    .center()
                    .radius(4.0)
                    .fill(p.bg_panel)
                    .border(1.0, p.border)
                    .child(
                        text(badge)
                            .font(TextStyle::new(9.5, 600.0).mono())
                            .color(p.text_dim)
                            .a11y_hidden(),
                    ),
            );
        }
        let tab_el = tab_el
            .child(el().size(7.0, 7.0).radius(3.5).fill(dot_color))
            .child(
                text(truncate_tab_title(&tab.title, 26))
                    .font(mono)
                    .max_w(200.0)
                    .color(if is_active { p.text } else { p.text_dim })
                    .a11y_hidden(),
            )
            .child(
                el().key(format!("terminal-tab-close-{vis_idx}"))
                    .role("button")
                    .label(format!("Close {}", tab.id))
                    .focusable(true)
                    .size(16.0, 16.0)
                    .center()
                    .radius(4.0)
                    .hover(p.bg_hover)
                    .on_press(move |s: &mut S, tx: &mut Tx| on_close(s, idx, tx))
                    .child(text("×").font(type_::LABEL).color(p.text_dim).a11y_hidden()),
            );
        list = list.child(tab_el);
    }

    let on_new = hooks.on_new_tab.clone();
    let on_min = hooks.on_minimize.clone();
    let on_tab_drop_hover = hooks.on_drop_hover.clone();
    let on_tab_drop_files = hooks.on_drop_files.clone();

    let list_scroll = row()
        .grow(1.0)
        .min_w(0.0)
        .h_full()
        .center_y()
        .scroll_x()
        .scroll_x_wheel(true)
        .child(list);

    row()
        .key("terminal-tabs")
        .w_full()
        .h(38.0)
        .px(space::S2)
        .center_y()
        .gap(4.0)
        .fill(p.bg_panel)
        .border_sides([0.0, 0.0, 1.0, 0.0], p.border)
        .on_drop_hover(move |s: &mut S, over: bool, tx: &mut Tx| on_tab_drop_hover(s, over, tx))
        .on_drop_files(
            move |s: &mut S, files: &[std::path::PathBuf], tx: &mut Tx| {
                on_tab_drop_files(s, files.to_vec(), tx);
            },
        )
        .child(list_scroll)
        .child(
            row()
                .gap(4.0)
                .center_y()
                .child(icon_btn(
                    "terminal-new",
                    "+",
                    "New terminal",
                    false,
                    p,
                    on_new,
                ))
                .child(icon_btn(
                    "terminal-minimize",
                    "‹",
                    "Minimize terminal",
                    false,
                    p,
                    on_min,
                )),
        )
}

fn icon_btn<S: 'static>(
    key: &'static str,
    glyph: &'static str,
    a11y_label: &'static str,
    active: bool,
    p: SeltPalette,
    on_press: TerminalTxHook<S>,
) -> El {
    el().key(key)
        .role("button")
        .label(a11y_label)
        .checked(active)
        .focusable(true)
        .size(28.0, 28.0)
        .center()
        .radius(7.0)
        .fill(if active {
            p.bg_raised
        } else {
            Color::TRANSPARENT
        })
        .hover(p.bg_raised)
        .border(1.0, if active { p.accent } else { Color::TRANSPARENT })
        .on_press(move |s: &mut S, tx: &mut Tx| on_press(s, tx))
        .child(
            text(glyph)
                .font(TextStyle::new(14.0, 500.0))
                .color(if active { p.accent } else { p.text_dim })
                .a11y_hidden(),
        )
}

pub fn terminal_pane<S: 'static>(s: &S, theme: ThemeId, hooks: &TerminalHooks<S>) -> El {
    terminal_pane_with_footer(s, theme, hooks, None)
}

pub fn terminal_pane_with_footer<S: 'static>(
    s: &S,
    theme: ThemeId,
    hooks: &TerminalHooks<S>,
    footer: Option<El>,
) -> El {
    let p = palette(theme);
    let mgr = (hooks.get)(s);

    let mut root = col()
        .key("terminal-pane")
        .grow(1.0)
        .min_w(0.0)
        .min_h(0.0)
        .h_full()
        .radius(10.0)
        .clip_rounded(10.0)
        .fill(p.bg)
        .border(1.0, p.border)
        .child(tab_bar(mgr, p, hooks));

    let Some(tab) = mgr.active_tab() else {
        return root.child(empty_placeholder((hooks.has_project)(s), p, hooks));
    };

    let is_core_agent = matches!(tab.kind, TerminalTabKind::Agent { .. });
    let term_theme = terminal_theme(theme, is_core_agent);
    let highlights = mgr
        .find
        .open
        .then_some((mgr.find.matches.as_slice(), mgr.find.active_index));
    let snap = tab.emulator.snapshot(&term_theme, highlights);
    let (cell_w, line_h) = mgr.cell_metrics();
    let mono = TextStyle::new(f32::from(mgr.font_size.clamp(10, 20)), 400.0)
        .family(code_font_family(&mgr.font_family));
    let on_layout = hooks.on_viewport_layout.clone();
    let on_wheel = hooks.on_wheel.clone();
    let on_key = hooks.on_key.clone();
    let on_paste = hooks.on_paste.clone();
    let on_sel_drag = hooks.on_selection_drag.clone();
    let on_copy = hooks.on_copy.clone();
    let on_select_all = hooks.on_select_all.clone();
    let on_open_link = hooks.on_open_link.clone();
    let on_transcript_fold = hooks.on_transcript_fold.clone();
    let ime_active = (hooks.is_ime_active)(s);
    let drop_hover = (hooks.is_drop_hover)(s);
    let on_drop_hover = hooks.on_drop_hover.clone();
    let on_drop_files = hooks.on_drop_files.clone();
    let on_context = hooks.on_context_menu.clone();
    let get_mgr = hooks.get.clone();
    let get_mgr_key = hooks.get.clone();

    let mut rows_col = col().w_full().px(12.0).py(10.0).gap(0.0);
    for line in &snap.lines {
        let mut t = text(line.text.clone())
            .font(mono)
            .color(term_theme.fg)
            .a11y_hidden();
        if !line.spans.is_empty() {
            t = t.spans(line.spans.clone());
        }
        let mut row_el = el().w_full().h(line_h).child(t);
        if !line.strikeout_cols.is_empty() {
            for &(c_start, c_end, color) in &line.strikeout_cols {
                let x = (c_start as f32) * cell_w;
                let w = ((c_end.saturating_sub(c_start)).max(1) as f32) * cell_w;
                row_el = row_el.child(
                    el().absolute(x, (line_h * 0.52).round())
                        .size(w, 1.0)
                        .fill(color),
                );
            }
        }
        rows_col = rows_col.child(row_el);
    }

    let mut viewport = col()
        .key("terminal-viewport")
        .role("region")
        .label(format!("Terminal {}", tab.id))
        .focusable(true)
        .focus_on_press()
        .cursor(Cursor::Text)
        .grow(1.0)
        .w_full()
        .min_h(0.0)
        .clip_rounded(0.0)
        .on_layout_tx(move |s: &mut S, rect: [f32; 4], tx: &mut Tx| {
            on_layout(s, rect, tx);
        })
        .on_drag(move |s: &mut S, drag, tx| {
            if drag.cancelled() {
                return;
            }
            let press_mods = drag.press_mods();
            let link_mod = if cfg!(target_os = "macos") {
                press_mods.cmd
            } else {
                press_mods.ctrl
            };
            if link_mod
                && matches!(drag.phase, Phase::Down | Phase::Move)
                && get_mgr(s).link_at_pixel(drag.x, drag.y).is_some()
            {
                return;
            }
            let is_click = drag.phase == Phase::Up
                && drag.clicks <= 1
                && (drag.x - drag.start_x).hypot(drag.y - drag.start_y) < 3.0;
            if is_click {
                let mgr_ref = get_mgr(s);
                let plain_core_alt = !link_mod
                    && !press_mods.alt
                    && !press_mods.shift
                    && mgr_ref.selected_text().is_none()
                    && mgr_ref.active_tab().is_some_and(|t| {
                        matches!(t.kind, TerminalTabKind::Agent { .. })
                            && t.emulator.mode_flags().contains(TermMode::ALT_SCREEN)
                    });
                if plain_core_alt
                    && let Some(TerminalLinkTarget::TranscriptFold(id)) =
                        mgr_ref.link_at_pixel(drag.x, drag.y)
                {
                    on_transcript_fold(s, id, tx);
                    return;
                }
                if link_mod && let Some(target) = mgr_ref.link_at_pixel(drag.x, drag.y) {
                    if let TerminalLinkTarget::TranscriptFold(id) = target {
                        on_transcript_fold(s, id, tx);
                    } else {
                        on_open_link(s, target, tx);
                    }
                    return;
                }
            }
            on_sel_drag(
                s,
                drag.phase,
                drag.x,
                drag.y,
                drag.start_x,
                drag.start_y,
                drag.clicks,
                press_mods.shift,
                tx,
            );
        })
        .on_secondary_press(move |s: &mut S, press, tx| on_context(s, press, tx))
        .on_wheel(move |s: &mut S, ev: WheelEvent, tx: &mut Tx| on_wheel(s, ev, tx))
        .on_key(move |s: &mut S, ev: &KeyEvent, tx: &mut Tx| {
            let has_selection = get_mgr_key(s).selected_text().is_some();
            if has_selection && ev.is_command('c') && !ev.mods.shift && !ev.mods.alt {
                on_copy(s, tx);
                return true;
            }
            if cfg!(target_os = "macos")
                && ev.is_command('a')
                && !ev.mods.shift
                && !ev.mods.alt
            {
                on_select_all(s, tx);
                return true;
            }
            on_key(s, ev, tx)
        })
        .on_paste(move |s: &mut S, txt: &str, tx: &mut Tx| on_paste(s, txt.to_string(), tx))
        .on_drop_hover(move |s: &mut S, over: bool, tx: &mut Tx| on_drop_hover(s, over, tx))
        .on_drop_files(
            move |s: &mut S, files: &[std::path::PathBuf], tx: &mut Tx| {
                on_drop_files(s, files.to_vec(), tx);
            },
        )
        .child(rows_col);

    if let Some(overlay) = find_overlay(
        &mgr.find,
        mgr.last_viewport_width(),
        p,
        hooks.get_find_mut.clone(),
        hooks.on_find_step.clone(),
        hooks.on_toggle_find.clone(),
    ) {
        viewport = viewport.child(overlay);
    }

    if drop_hover {
        viewport = viewport.child(
            el().key("terminal-drop-highlight")
                .absolute(0.0, 0.0)
                .w_full()
                .h_full()
                .center()
                .fill(p.accent.alpha(0.08))
                .border(2.0, p.accent)
                .radius(radius::SM)
                .child(
                    el().px(14.0)
                        .py(8.0)
                        .radius(radius::MD)
                        .fill(p.bg_panel)
                        .border(1.0, p.accent)
                        .child(
                            text("Drop files for the terminal")
                                .font(TextStyle::new(12.5, 500.0))
                                .color(p.text),
                        ),
                )
                .a11y_hidden(),
        );
    }

    let preedit_anchor = if let Some(cursor) = snap.cursor {
        let cx = 12.0 + (cursor.col as f32) * cell_w;
        let cy = 10.0 + (cursor.row as f32) * line_h;
        let mut cursor_el = match cursor.shape {
            CursorShape::Block => el()
                .key("terminal-cursor")
                .absolute(cx, cy)
                .size(cell_w, line_h)
                .fill(term_theme.cursor.alpha(0.45)),
            CursorShape::HollowBlock => el()
                .key("terminal-cursor")
                .absolute(cx, cy)
                .size(cell_w, line_h)
                .border(1.0, term_theme.cursor),
            CursorShape::Underline => el()
                .key("terminal-cursor")
                .absolute(cx, cy + line_h - 2.0)
                .size(cell_w, 2.0)
                .fill(term_theme.cursor),
            CursorShape::Beam | CursorShape::Hidden => el()
                .key("terminal-cursor")
                .absolute(cx, cy + 1.0)
                .size(2.0, (line_h - 2.0).max(4.0))
                .fill(term_theme.cursor),
        };
        if ime_active {
            cursor_el = cursor_el.ime_cursor().ime_purpose(ImePurpose::Terminal);
        }
        viewport = viewport.child(cursor_el);
        Some((cx, cy))
    } else if ime_active {
        viewport = viewport.child(
            el().key("terminal-ime-anchor")
                .absolute(12.0, 10.0)
                .size(1.0, line_h)
                .ime_cursor()
                .ime_purpose(ImePurpose::Terminal)
                .a11y_hidden(),
        );
        Some((12.0, 10.0))
    } else {
        None
    };

    if let Some((px, py)) = preedit_anchor
        && let Some(preedit) = mgr.ime_preedit.as_deref().filter(|t| !t.is_empty())
    {
        viewport = viewport.child(
            el().key("terminal-ime-preedit")
                .absolute(px, py)
                .h(line_h)
                .fill(term_theme.bg)
                .border_sides([0.0, 0.0, 1.5, 0.0], term_theme.cursor)
                .child(text(preedit).font(mono).color(term_theme.fg))
                .a11y_hidden(),
        );
    }

    if snap.display_offset > 0 {
        let on_bottom = hooks.on_jump_bottom.clone();
        viewport = viewport.child(
            el().key("terminal-scroll-bottom")
                .role("button")
                .label("Jump to latest output")
                .focusable(true)
                .absolute(12.0, 12.0)
                .h(22.0)
                .px(space::S2)
                .center()
                .radius(radius::SM)
                .fill(p.bg_raised)
                .hover(p.bg_hover)
                .border(1.0, p.accent)
                .on_press(move |s: &mut S, tx: &mut Tx| on_bottom(s, tx))
                .child(
                    text(format!("↑ {} lines · Bottom", snap.display_offset))
                        .font(type_::LABEL)
                        .color(p.accent)
                        .a11y_hidden(),
                ),
        );
    }

    root = root.child(viewport);

    if let Some(code) = tab.exited_code {
        root = root.child(
            row()
                .key("terminal-exit-banner")
                .w_full()
                .h(24.0)
                .px(space::S3)
                .center_y()
                .fill(p.bg_panel)
                .border_sides([1.0, 0.0, 0.0, 0.0], p.border)
                .child(
                    text(format!("Process exited with code {code}"))
                        .font(type_::LABEL)
                        .color(if code == 0 { p.text_dim } else { p.red }),
                ),
        );
    }

    if let Some(foot) = footer {
        root = root.child(foot);
    }

    root
}

#[cfg(test)]
mod tests {
    use super::*;
    use rune::{Env, Runtime};

    struct TestApp {
        mgr: TerminalManager,
    }

    fn hooks() -> TerminalHooks<TestApp> {
        TerminalHooks {
            get: Rc::new(|s| &s.mgr),
            get_find_mut: Rc::new(|s| &mut s.mgr.find.query),
            has_project: Rc::new(|_| false),
            on_new_tab: Rc::new(|_, _| {}),
            on_new_agent: Rc::new(|_, _| {}),
            on_new_shell: Rc::new(|_, _| {}),
            on_open_folder: Rc::new(|_, _| {}),
            on_activate_tab: Rc::new(|s, idx, _| s.mgr.activate_tab(idx)),
            on_close_tab: Rc::new(|s, idx, _| s.mgr.close_tab(idx)),
            on_move_tab: Rc::new(|s, from, to, _| s.mgr.move_tab(from, to)),
            on_toggle_find: Rc::new(|s, _| {
                s.mgr.toggle_find();
            }),
            on_find_step: Rc::new(|s, dir, _| s.mgr.step_find(dir)),
            on_jump_bottom: Rc::new(|s, _| s.mgr.scroll_active_to_bottom()),
            on_viewport_layout: Rc::new(|s, rect, _| {
                s.mgr.resize_active_to_pixels(rect[2], rect[3]);
            }),
            on_wheel: Rc::new(|s, ev, _| s.mgr.handle_wheel(ev.dy, ev.x, ev.y)),
            on_key: Rc::new(|s, ev, _| s.mgr.send_key(ev)),
            on_paste: Rc::new(|s, txt, _| s.mgr.send_paste(&txt)),
            on_selection_drag: Rc::new(|s, phase, x, y, dx, dy, clicks, _shift, _| {
                if s.mgr.handle_mouse_event(phase, x, y, false) {
                    return;
                }
                match phase {
                    Phase::Down => s.mgr.start_selection(x, y, clicks),
                    Phase::Move => s.mgr.update_selection(x, y),
                    Phase::Up if clicks == 1 && (x - dx).hypot(y - dy) < 3.0 => {
                        s.mgr.clear_selection();
                    }
                    Phase::Up => {}
                }
            }),
            on_copy: Rc::new(|_, _| {}),
            on_select_all: Rc::new(|s, _| s.mgr.select_all()),
            on_open_link: Rc::new(|_, _, _| {}),
            on_transcript_fold: Rc::new(|s, id, _| s.mgr.send_transcript_fold(id)),
            is_ime_active: Rc::new(|_| true),
            is_drop_hover: Rc::new(|_| false),
            on_drop_hover: Rc::new(|_, _, _| {}),
            on_drop_files: Rc::new(|_, _, _| {}),
            on_context_menu: Rc::new(|_, _, _| {}),
            on_minimize: Rc::new(|_, _| {}),
        }
    }

    #[test]
    fn terminal_pane_renders_ansi_grid_tabs_and_find_bar_in_rune_runtime() {
        let mut mgr = TerminalManager::new(None);
        mgr.seed_demo_tab("zsh", b"\x1b[32mok\x1b[0m selt-terminal rendered\r\n$ ");
        mgr.find.open = true;
        mgr.find.query.text = "selt-terminal".into();
        mgr.refresh_find();

        let mut rt = Runtime::new(
            TestApp { mgr },
            |s, _| terminal_pane(s, ThemeId::Dark, &hooks()),
            (640.0, 480.0),
            Env::new(true, 1.0),
        );
        rt.frame(0.0);

        assert!(rt.presented("terminal-pane").is_some());
        assert!(rt.presented("terminal-tabs").is_some());
        assert!(rt.presented("terminal-tab-0").is_some());
        assert!(rt.presented("terminal-find-bar").is_some());
        assert!(rt.presented("terminal-viewport").is_some());
        assert!(rt.presented("terminal-cursor").is_some());

        rt.click("terminal-find-close");
        assert!(!rt.state.mgr.find.open);
        assert!(rt.find("terminal-find-bar").is_none());
    }
}
