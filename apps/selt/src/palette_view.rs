//! Modal view builder and hooks for the unified Omnibar / Command Palette.

use std::rc::Rc;

use rune::tok::{TextStyle, radius, type_};
use rune::{
    Align, Color, Cursor, El, Key, ScrollSpec, TextEdit, Tx, col, el, row, text, text_input,
};
use selt_runtime::session_search::SessionHit;

use crate::palette::{
    MAX_PALETTE_RESULTS, PaletteItem, PaletteMode, PaletteNav, PaletteState, category_label,
};
use crate::theme::SeltPalette;

pub type PaletteTxHook<S> = Rc<dyn Fn(&mut S, &mut Tx)>;
pub type PaletteArgHook<S, A> = Rc<dyn Fn(&mut S, A, &mut Tx)>;
pub type PaletteHitHook<S> = Rc<dyn Fn(&mut S, String, usize, usize, &mut Tx)>;

#[derive(Clone)]
pub struct PaletteHooks<S: 'static> {
    pub get_query_mut: Rc<dyn Fn(&mut S) -> &mut TextEdit>,
    pub on_query_change: PaletteTxHook<S>,
    pub on_switch_mode: PaletteArgHook<S, PaletteMode>,
    pub on_navigate: PaletteArgHook<S, PaletteNav>,
    pub on_submit: PaletteTxHook<S>,
    pub on_close: PaletteTxHook<S>,
    pub on_run_command: PaletteArgHook<S, &'static str>,
    pub on_open_file: PaletteArgHook<S, String>,
    pub on_open_content_hit: PaletteHitHook<S>,
    pub on_select_project: PaletteArgHook<S, usize>,
    pub on_open_github: PaletteArgHook<S, String>,
    pub on_open_session: PaletteArgHook<S, SessionHit>,
}

fn mode_tab<S: 'static>(
    key: &'static str,
    label: &'static str,
    mode: PaletteMode,
    active: PaletteMode,
    p: SeltPalette,
    on_switch: PaletteArgHook<S, PaletteMode>,
) -> El {
    let selected = mode == active;
    el().key(key)
        .role("button")
        .label(label)
        .checked(selected)
        .focusable(true)
        .h_full()
        .px(2.0)
        .shrink_by(0.0)
        .center()
        .cursor(Cursor::Pointer)
        .border_sides(
            [0.0, 0.0, 2.0, 0.0],
            if selected {
                p.accent
            } else {
                Color::TRANSPARENT
            },
        )
        .hover(if selected {
            Color::TRANSPARENT
        } else {
            p.bg_hover.alpha(0.45)
        })
        .on_press(move |s: &mut S, tx: &mut Tx| on_switch(s, mode, tx))
        .child(
            text(label)
                .font(TextStyle::new(12.0, if selected { 600.0 } else { 500.0 }))
                .color(if selected { p.text } else { p.text_dim })
                .a11y_hidden(),
        )
}

struct RowSpec {
    key: String,
    a11y_label: String,
    title: String,
    detail: String,
    title_color: Color,
    is_selected: bool,
    mono_title: bool,
}

fn result_row<S: 'static>(
    spec: RowSpec,
    p: SeltPalette,
    on_press: impl Fn(&mut S, &mut Tx) + 'static,
) -> El {
    let mut r = row()
        .key(spec.key)
        .role("button")
        .label(spec.a11y_label)
        .checked(spec.is_selected)
        .focusable(true)
        .w_full()
        .h(32.0)
        .px(10.0)
        .center_y()
        .justify_between()
        .gap(10.0)
        .radius(radius::SM)
        .cursor(Cursor::Pointer)
        .fill(if spec.is_selected {
            p.accent.alpha(0.09)
        } else {
            Color::TRANSPARENT
        })
        .hover(if spec.is_selected {
            p.accent.alpha(0.12)
        } else {
            p.bg_hover.alpha(0.65)
        })
        .on_press(on_press)
        .child(
            text(spec.title)
                .font(if spec.mono_title {
                    TextStyle::new(12.0, 500.0).mono()
                } else {
                    type_::BODY
                })
                .color(spec.title_color)
                .truncate()
                .grow(1.0)
                .min_w(0.0)
                .a11y_hidden(),
        );
    if !spec.detail.is_empty() {
        r = r.child(
            el().px(6.0)
                .h(18.0)
                .shrink_by(0.0)
                .max_w(260.0)
                .center()
                .radius(4.0)
                .fill(p.bg_raised)
                .child(
                    text(spec.detail)
                        .font(TextStyle::new(10.5, 400.0).mono())
                        .color(p.text_dim)
                        .truncate()
                        .a11y_hidden(),
                ),
        );
    }
    r
}

pub(crate) fn format_shortcut(raw: &str) -> String {
    if raw.is_empty() {
        return String::new();
    }
    if cfg!(target_os = "macos") {
        raw.replace("CmdOrCtrl+", "⌘")
            .replace("Shift+", "⇧")
            .replace("Alt+", "⌥")
            .replace("Ctrl+", "⌃")
    } else {
        raw.replace("CmdOrCtrl+", "Ctrl+")
    }
}

fn status_line(state: &PaletteState, item_count: usize) -> Option<(String, bool)> {
    if state.bg_search.searching {
        return Some(("Searching…".to_string(), false));
    }
    if let Some(err) = &state.search_error {
        return Some((err.clone(), true));
    }
    match state.mode {
        PaletteMode::ContentSearch if state.query.text.trim().is_empty() => Some((
            "Type a regular expression to search file contents.".to_string(),
            false,
        )),
        PaletteMode::ContentSearch if item_count == 0 => {
            Some(("No content matches.".to_string(), false))
        }
        PaletteMode::ContentSearch if state.content_truncated => {
            Some((format!("{item_count}+ matches (refine to narrow)"), false))
        }
        PaletteMode::ContentSearch => Some((
            if item_count == 1 {
                "1 match".to_string()
            } else {
                format!("{item_count} matches")
            },
            false,
        )),
        PaletteMode::All if state.file_truncated && item_count > 0 => Some((
            "Showing top file, command, and project matches. Switch tabs to narrow.".to_string(),
            false,
        )),
        PaletteMode::QuickOpen if state.file_truncated => Some((
            format!("{MAX_PALETTE_RESULTS}+ files (refine to narrow)"),
            false,
        )),
        PaletteMode::Sessions if item_count == 0 => Some((
            "No matching past sessions for this project.".to_string(),
            false,
        )),
        PaletteMode::Sessions => Some((
            if item_count == 1 {
                "1 session · Enter to resume".to_string()
            } else {
                format!("{item_count} sessions · Enter to resume")
            },
            false,
        )),
        _ if item_count == 0 => Some(("No matches.".to_string(), false)),
        _ => None,
    }
}

pub fn palette_overlay<S: 'static>(
    state: &PaletteState,
    shortcuts: &selt_shared::commands::ShortcutMap,
    p: SeltPalette,
    hooks: &PaletteHooks<S>,
) -> Option<El> {
    if !state.open {
        return None;
    }

    let mono = TextStyle::new(11.5, 400.0).mono();
    let on_close_bg = hooks.on_close.clone();
    let on_close_btn = hooks.on_close.clone();
    let on_close_esc = hooks.on_close.clone();
    let get_query_mut = hooks.get_query_mut.clone();
    let on_query_change = hooks.on_query_change.clone();
    let on_nav = hooks.on_navigate.clone();
    let on_submit = hooks.on_submit.clone();

    let (title, placeholder) = match state.mode {
        PaletteMode::All => (
            "Omnibar",
            "Search files, run command, or paste GitHub Issue / PR…",
        ),
        PaletteMode::QuickOpen => ("Quick Open", "Open a project file or paste GitHub ref…"),
        PaletteMode::Commands => (
            "Command Palette",
            "Search commands, projects, or GitHub Issue / PR…",
        ),
        PaletteMode::ContentSearch => ("Search Contents", "Regular expression…"),
        PaletteMode::Sessions => (
            "Search Sessions",
            "Filter past agent sessions by prompt or tool…",
        ),
    };

    let (status, list) = state.with_items(|items| {
        let selected_idx = if items.is_empty() {
            0
        } else {
            state.selected.min(items.len() - 1)
        };
        let status = status_line(state, items.len());

        let mut list = col()
            .key("palette-results")
            .w_full()
            .grow(1.0)
            .min_h(0.0)
            .gap(2.0)
            .scroll(ScrollSpec::default());

        for (idx, item) in items.iter().enumerate() {
            let is_selected = idx == selected_idx;
            let row_key = item.row_key(idx);
            let row_el = match item {
                PaletteItem::Github(gh) => {
                    let raw_ref = gh.raw_ref.clone();
                    let on_gh = hooks.on_open_github.clone();
                    result_row(
                        RowSpec {
                            key: row_key,
                            a11y_label: gh.label.clone(),
                            title: gh.label.clone(),
                            detail: "GitHub Intake · Send to terminal".to_string(),
                            title_color: p.accent,
                            is_selected,
                            mono_title: false,
                        },
                        p,
                        move |s: &mut S, tx: &mut Tx| on_gh(s, raw_ref.clone(), tx),
                    )
                }
                PaletteItem::File(m) => {
                    let rel = m.rel_path.clone();
                    let title = rel.rsplit('/').next().unwrap_or(&rel).to_string();
                    let on_open = hooks.on_open_file.clone();
                    result_row(
                        RowSpec {
                            key: row_key,
                            a11y_label: m.rel_path.clone(),
                            title,
                            detail: m.rel_path.clone(),
                            title_color: p.text,
                            is_selected,
                            mono_title: true,
                        },
                        p,
                        move |s: &mut S, tx: &mut Tx| on_open(s, rel.clone(), tx),
                    )
                }
                PaletteItem::Command(def) => {
                    let cmd = def.command;
                    let on_run = hooks.on_run_command.clone();
                    let cat = category_label(def.category);
                    let raw_sc = shortcuts
                        .get(def.command)
                        .map(String::as_str)
                        .unwrap_or(def.default_shortcut);
                    let shortcut = if raw_sc.is_empty() {
                        String::new()
                    } else {
                        crate::shortcuts::format_platform_shortcut(raw_sc)
                    };
                    let detail = if shortcut.is_empty() {
                        cat.to_string()
                    } else {
                        format!("{cat} · {shortcut}")
                    };
                    result_row(
                        RowSpec {
                            key: row_key,
                            a11y_label: def.label.to_string(),
                            title: def.label.to_string(),
                            detail,
                            title_color: p.text,
                            is_selected,
                            mono_title: false,
                        },
                        p,
                        move |s: &mut S, tx: &mut Tx| on_run(s, cmd, tx),
                    )
                }
                PaletteItem::Project { index, name, root } => {
                    let proj_idx = *index;
                    let on_proj = hooks.on_select_project.clone();
                    result_row(
                        RowSpec {
                            key: row_key,
                            a11y_label: format!("Project {name}"),
                            title: name.clone(),
                            detail: format!("Project · {root}"),
                            title_color: p.text,
                            is_selected,
                            mono_title: false,
                        },
                        p,
                        move |s: &mut S, tx: &mut Tx| on_proj(s, proj_idx, tx),
                    )
                }
                PaletteItem::Content(m) => {
                    let rel = m.rel_path.clone();
                    let line = m.line;
                    let col_num = m.col;
                    let on_hit = hooks.on_open_content_hit.clone();
                    col()
                        .key(row_key)
                        .role("button")
                        .label(format!("{}:{}", m.rel_path, m.line))
                        .checked(is_selected)
                        .focusable(true)
                        .w_full()
                        .px(10.0)
                        .py(7.0)
                        .gap(2.0)
                        .radius(radius::SM)
                        .cursor(Cursor::Pointer)
                        .fill(if is_selected {
                            p.accent.alpha(0.09)
                        } else {
                            Color::TRANSPARENT
                        })
                        .hover(if is_selected {
                            p.accent.alpha(0.12)
                        } else {
                            p.bg_hover.alpha(0.65)
                        })
                        .on_press(move |s: &mut S, tx: &mut Tx| {
                            on_hit(s, rel.clone(), line, col_num, tx)
                        })
                        .child(
                            text(format!("{}:{}:{}", m.rel_path, m.line, m.col))
                                .font(mono)
                                .color(p.accent)
                                .truncate()
                                .a11y_hidden(),
                        )
                        .child(
                            text(m.preview.clone())
                                .font(mono)
                                .color(p.text_dim)
                                .truncate()
                                .a11y_hidden(),
                        )
                }
                PaletteItem::Session(hit) => {
                    let hit_clone = hit.clone();
                    let on_sess = hooks.on_open_session.clone();
                    let heading = hit
                        .title
                        .as_deref()
                        .filter(|t| !t.is_empty())
                        .unwrap_or(&hit.session_id);
                    col()
                        .key(row_key)
                        .role("button")
                        .label(format!("Resume session {heading}"))
                        .checked(is_selected)
                        .focusable(true)
                        .w_full()
                        .px(10.0)
                        .py(7.0)
                        .gap(2.0)
                        .radius(radius::SM)
                        .cursor(Cursor::Pointer)
                        .fill(if is_selected {
                            p.accent.alpha(0.09)
                        } else {
                            Color::TRANSPARENT
                        })
                        .hover(if is_selected {
                            p.accent.alpha(0.12)
                        } else {
                            p.bg_hover.alpha(0.65)
                        })
                        .on_press(move |s: &mut S, tx: &mut Tx| on_sess(s, hit_clone.clone(), tx))
                        .child(
                            text(format!("{heading} · {}", hit.role))
                                .font(mono)
                                .color(p.accent)
                                .truncate()
                                .a11y_hidden(),
                        )
                        .child(
                            text(hit.snippet.clone())
                                .font(mono)
                                .color(p.text_dim)
                                .truncate()
                                .a11y_hidden(),
                        )
                }
            };
            list = list.child(row_el);
        }
        (status, list)
    });

    let mut modal = col()
        .key("command-palette")
        .role("dialog")
        .label(title)
        .modal_tx(true, move |s: &mut S, tx: &mut Tx| on_close_bg(s, tx))
        .modal_scope("app-modal-host")
        .on_key_preview(move |s: &mut S, ev, tx| match ev.key {
            Key::Escape => {
                on_close_esc(s, tx);
                true
            }
            Key::Down => {
                on_nav(s, PaletteNav::Next, tx);
                true
            }
            Key::Up => {
                on_nav(s, PaletteNav::Prev, tx);
                true
            }
            Key::Home => {
                on_nav(s, PaletteNav::First, tx);
                true
            }
            Key::End => {
                on_nav(s, PaletteNav::Last, tx);
                true
            }
            _ => false,
        })
        .w(600.0)
        .h(440.0)
        .radius(radius::LG)
        .continuous_corners()
        .clip_rounded(radius::LG)
        .fill(p.bg)
        .border(1.0, p.border)
        .child(
            row()
                .key("palette-header")
                .w_full()
                .h(42.0)
                .px(16.0)
                .center_y()
                .justify_between()
                .fill(p.bg_panel)
                .border_sides([0.0, 0.0, 1.0, 0.0], p.border.alpha(0.55))
                .child(text(title).font(TextStyle::new(13.0, 600.0)).color(p.text))
                .child(
                    el().key("palette-close")
                        .role("button")
                        .label("Close palette")
                        .focusable(true)
                        .h(22.0)
                        .px(7.0)
                        .shrink_by(0.0)
                        .center()
                        .radius(radius::SM)
                        .cursor(Cursor::Pointer)
                        .fill(p.bg_raised)
                        .hover(p.bg_hover)
                        .on_press(move |s: &mut S, tx: &mut Tx| on_close_btn(s, tx))
                        .child(
                            text("Esc")
                                .font(TextStyle::new(10.5, 500.0).mono())
                                .color(p.text_dim)
                                .a11y_hidden(),
                        ),
                ),
        )
        .child(
            el().key("palette-query-wrap")
                .w_full()
                .px(14.0)
                .pt(12.0)
                .pb(8.0)
                .fill(p.bg_panel)
                .child(
                    text_input(&state.query, TextStyle::new(13.0, 400.0))
                        .key("palette-query")
                        .label("Command palette query")
                        .single_line()
                        .autofocus()
                        .align_y(Align::Center)
                        .w_full()
                        .h(34.0)
                        .px(12.0)
                        .radius(radius::MD)
                        .fill(p.bg)
                        .border(1.0, p.border)
                        .color(p.text)
                        .placeholder(placeholder, p.text_dim)
                        .on_edit(move |s: &mut S| get_query_mut(s))
                        .on_input_change(move |s: &mut S, tx: &mut Tx| on_query_change(s, tx))
                        .on_submit(move |s: &mut S, tx: &mut Tx| on_submit(s, tx)),
                ),
        )
        .child(
            row()
                .key("palette-mode-tabs")
                .w_full()
                .h(36.0)
                .px(16.0)
                .gap(18.0)
                .fill(p.bg_panel)
                .border_sides([0.0, 0.0, 1.0, 0.0], p.border.alpha(0.55))
                .scroll_x()
                .child(mode_tab(
                    "palette-mode-all",
                    "All",
                    PaletteMode::All,
                    state.mode,
                    p,
                    hooks.on_switch_mode.clone(),
                ))
                .child(mode_tab(
                    "palette-mode-files",
                    "Files",
                    PaletteMode::QuickOpen,
                    state.mode,
                    p,
                    hooks.on_switch_mode.clone(),
                ))
                .child(mode_tab(
                    "palette-mode-commands",
                    "Commands",
                    PaletteMode::Commands,
                    state.mode,
                    p,
                    hooks.on_switch_mode.clone(),
                ))
                .child(mode_tab(
                    "palette-mode-grep",
                    "Contents",
                    PaletteMode::ContentSearch,
                    state.mode,
                    p,
                    hooks.on_switch_mode.clone(),
                ))
                .child(mode_tab(
                    "palette-mode-sessions",
                    "Sessions",
                    PaletteMode::Sessions,
                    state.mode,
                    p,
                    hooks.on_switch_mode.clone(),
                )),
        );

    if let Some((msg, is_err)) = status {
        modal = modal.child(
            el().key("palette-status").w_full().px(16.0).pt(8.0).child(
                text(msg)
                    .font(type_::LABEL)
                    .color(if is_err { p.red } else { p.text_dim }),
            ),
        );
    }

    modal = modal.child(
        col()
            .key("palette-results-wrap")
            .w_full()
            .grow(1.0)
            .min_h(0.0)
            .padding(8.0)
            .child(list),
    );

    Some(
        col()
            .key("palette-backdrop")
            .absolute(0.0, 0.0)
            .w_full()
            .h_full()
            .pt(64.0)
            .items_center()
            .fill(p.bg.alpha(0.65))
            .child(modal),
    )
}
