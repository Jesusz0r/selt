//! Unified Command Palette, Quick Open, and Content Search modal overlay.

use std::path::Path;
use std::rc::Rc;

use rune::tok::{TextStyle, radius, space, type_};
use rune::{Align, Color, El, ScrollSpec, TextEdit, Tx, col, el, row, text, text_input};
use selt_runtime::search::{ContentMatch, QuickOpenMatch, content_search, quick_open_search};
use selt_shared::commands::COMMAND_DEFINITIONS;

use crate::theme::SeltPalette;

const MAX_PALETTE_RESULTS: usize = 40;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PaletteMode {
    Commands,
    QuickOpen,
    ContentSearch,
}

pub struct PaletteState {
    pub open: bool,
    pub mode: PaletteMode,
    pub query: TextEdit,
    pub file_matches: Vec<QuickOpenMatch>,
    pub content_matches: Vec<ContentMatch>,
    pub search_error: Option<String>,
}

impl Default for PaletteState {
    fn default() -> Self {
        Self {
            open: false,
            mode: PaletteMode::Commands,
            query: TextEdit::new(""),
            file_matches: Vec::new(),
            content_matches: Vec::new(),
            search_error: None,
        }
    }
}

impl PaletteState {
    pub fn open_with(&mut self, mode: PaletteMode, project_root: Option<&Path>) {
        self.open = true;
        self.mode = mode;
        self.query = TextEdit::new("");
        self.refresh_results(project_root);
    }

    pub fn close(&mut self) {
        self.open = false;
    }

    pub fn refresh_results(&mut self, project_root: Option<&Path>) {
        self.search_error = None;
        let query = self.query.text.clone();
        match self.mode {
            PaletteMode::Commands => {}
            PaletteMode::QuickOpen => {
                self.file_matches = project_root
                    .map(|root| quick_open_search(root, &query, MAX_PALETTE_RESULTS))
                    .unwrap_or_default();
            }
            PaletteMode::ContentSearch => {
                if let Some(root) = project_root {
                    match content_search(root, &query, false, MAX_PALETTE_RESULTS) {
                        Ok(hits) => self.content_matches = hits,
                        Err(err) => {
                            self.content_matches.clear();
                            self.search_error = Some(err);
                        }
                    }
                } else {
                    self.content_matches.clear();
                }
            }
        }
    }
}

pub type PaletteTxHook<S> = Rc<dyn Fn(&mut S, &mut Tx)>;
pub type PaletteArgHook<S, A> = Rc<dyn Fn(&mut S, A, &mut Tx)>;

#[derive(Clone)]
pub struct PaletteHooks<S: 'static> {
    pub get_query_mut: Rc<dyn Fn(&mut S) -> &mut TextEdit>,
    pub on_query_change: PaletteTxHook<S>,
    pub on_switch_mode: PaletteArgHook<S, PaletteMode>,
    pub on_close: PaletteTxHook<S>,
    pub on_run_command: PaletteArgHook<S, &'static str>,
    pub on_open_file: PaletteArgHook<S, String>,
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
        .h(24.0)
        .px(space::S2)
        .center()
        .radius(radius::SM)
        .fill(if selected { p.accent } else { p.bg_raised })
        .hover(if selected { p.accent } else { p.bg_hover })
        .border(1.0, if selected { p.accent } else { p.border })
        .on_press(move |s: &mut S, tx: &mut Tx| on_switch(s, mode, tx))
        .child(
            text(label)
                .font(type_::LABEL)
                .color(if selected { p.on_accent } else { p.text_dim })
                .a11y_hidden(),
        )
}

pub fn palette_overlay<S: 'static>(
    state: &PaletteState,
    p: SeltPalette,
    hooks: &PaletteHooks<S>,
) -> Option<El> {
    if !state.open {
        return None;
    }

    let mono = TextStyle::new(12.0, 400.0).mono();
    let on_close_bg = hooks.on_close.clone();
    let on_close_btn = hooks.on_close.clone();
    let get_query_mut = hooks.get_query_mut.clone();
    let on_query_change = hooks.on_query_change.clone();

    let placeholder = match state.mode {
        PaletteMode::Commands => "Type a command…",
        PaletteMode::QuickOpen => "Search files by name…",
        PaletteMode::ContentSearch => "Search text across project…",
    };

    let mut list = col()
        .key("palette-results")
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .gap(2.0)
        .scroll(ScrollSpec::default());

    let query_lower = state.query.text.trim().to_ascii_lowercase();
    match state.mode {
        PaletteMode::Commands => {
            let mut count = 0usize;
            for def in COMMAND_DEFINITIONS {
                if !query_lower.is_empty()
                    && !def.label.to_ascii_lowercase().contains(&query_lower)
                    && !def.command.to_ascii_lowercase().contains(&query_lower)
                {
                    continue;
                }
                let cmd = def.command;
                let on_run = hooks.on_run_command.clone();
                list = list.child(
                    row()
                        .key(format!("palette-cmd-{}", def.command))
                        .role("button")
                        .label(def.label)
                        .focusable(true)
                        .w_full()
                        .h(28.0)
                        .px(space::S2)
                        .center_y()
                        .justify_between()
                        .radius(radius::SM)
                        .hover(p.bg_hover)
                        .on_press(move |s: &mut S, tx: &mut Tx| on_run(s, cmd, tx))
                        .child(
                            text(def.label)
                                .font(type_::BODY)
                                .color(p.text)
                                .a11y_hidden(),
                        )
                        .child(
                            text(def.default_shortcut)
                                .font(mono)
                                .color(p.text_dim)
                                .a11y_hidden(),
                        ),
                );
                count += 1;
                if count >= MAX_PALETTE_RESULTS {
                    break;
                }
            }
        }
        PaletteMode::QuickOpen => {
            if state.file_matches.is_empty() {
                list = list.child(
                    text("No matching files")
                        .font(type_::BODY)
                        .color(p.text_dim),
                );
            } else {
                for (idx, m) in state.file_matches.iter().enumerate() {
                    let rel = m.rel_path.clone();
                    let on_open = hooks.on_open_file.clone();
                    list = list.child(
                        row()
                            .key(format!("palette-file-{idx}"))
                            .role("button")
                            .label(m.rel_path.clone())
                            .focusable(true)
                            .w_full()
                            .h(26.0)
                            .px(space::S2)
                            .center_y()
                            .radius(radius::SM)
                            .hover(p.bg_hover)
                            .on_press(move |s: &mut S, tx: &mut Tx| on_open(s, rel.clone(), tx))
                            .child(
                                text(m.rel_path.clone())
                                    .font(mono)
                                    .color(p.text)
                                    .truncate()
                                    .a11y_hidden(),
                            ),
                    );
                }
            }
        }
        PaletteMode::ContentSearch => {
            if let Some(err) = &state.search_error {
                list = list.child(text(err.clone()).font(type_::BODY).color(p.red));
            } else if state.content_matches.is_empty() {
                list = list.child(
                    text("No content matches")
                        .font(type_::BODY)
                        .color(p.text_dim),
                );
            } else {
                for (idx, m) in state.content_matches.iter().enumerate() {
                    let rel = m.rel_path.clone();
                    let on_open = hooks.on_open_file.clone();
                    list = list.child(
                        col()
                            .key(format!("palette-grep-{idx}"))
                            .role("button")
                            .label(format!("{}:{}", m.rel_path, m.line))
                            .focusable(true)
                            .w_full()
                            .padding(6.0)
                            .gap(2.0)
                            .radius(radius::SM)
                            .hover(p.bg_hover)
                            .on_press(move |s: &mut S, tx: &mut Tx| on_open(s, rel.clone(), tx))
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
                            ),
                    );
                }
            }
        }
    }

    let modal = col()
        .key("command-palette")
        .role("dialog")
        .label("Command Palette")
        .modal_tx(true, move |s: &mut S, tx: &mut Tx| on_close_bg(s, tx))
        .w(560.0)
        .h(380.0)
        .padding(space::S3)
        .gap(space::S2)
        .radius(radius::LG)
        .fill(p.bg_panel)
        .border(1.0, p.border)
        .child(
            row()
                .w_full()
                .center_y()
                .justify_between()
                .child(
                    row()
                        .gap(4.0)
                        .child(mode_tab(
                            "palette-mode-commands",
                            "Commands",
                            PaletteMode::Commands,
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
                            "palette-mode-grep",
                            "Grep",
                            PaletteMode::ContentSearch,
                            state.mode,
                            p,
                            hooks.on_switch_mode.clone(),
                        )),
                )
                .child(
                    el().key("palette-close")
                        .role("button")
                        .label("Close palette")
                        .focusable(true)
                        .h(22.0)
                        .px(space::S2)
                        .center()
                        .radius(radius::SM)
                        .fill(p.bg_raised)
                        .hover(p.bg_hover)
                        .border(1.0, p.border)
                        .on_press(move |s: &mut S, tx: &mut Tx| on_close_btn(s, tx))
                        .child(
                            text("Esc")
                                .font(type_::LABEL)
                                .color(p.text_dim)
                                .a11y_hidden(),
                        ),
                ),
        )
        .child(
            text_input(&state.query, TextStyle::new(13.0, 400.0))
                .key("palette-query")
                .label("Command palette query")
                .single_line()
                .align_y(Align::Center)
                .w_full()
                .h(30.0)
                .px(space::S2)
                .radius(radius::SM)
                .fill(p.bg_raised)
                .border(1.0, p.accent)
                .color(p.text)
                .placeholder(placeholder, p.text_dim)
                .on_edit(move |s: &mut S| get_query_mut(s))
                .on_input_change(move |s: &mut S, tx: &mut Tx| on_query_change(s, tx)),
        )
        .child(list);

    Some(
        col()
            .key("palette-backdrop")
            .absolute(0.0, 0.0)
            .w_full()
            .h_full()
            .pt(64.0)
            .items_center()
            .fill(Color::BLACK.alpha(0.45))
            .child(modal),
    )
}
