//! Floating terminal scrollback search state and overlay (`v0.1.80:src/main/terminal-find.ts`).

use std::rc::Rc;

use rune::tok::{radius, space, type_};
use rune::{Align, Color, Cursor, El, Key, TextEdit, TextStyle, Tx, el, row, text, text_input};
use selt_editor::kit::SeltPalette;

use crate::emulator::TerminalEmulator;

pub type FindEditHook<S> = Rc<dyn Fn(&mut S) -> &mut TextEdit>;
pub type FindStepHook<S> = Rc<dyn Fn(&mut S, i32, &mut Tx)>;
pub type FindCloseHook<S> = Rc<dyn Fn(&mut S, &mut Tx)>;

pub const MAX_TERMINAL_FIND_MATCHES: usize = 200;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SearchMatch {
    pub grid_line: i32,
    pub col: usize,
    pub len_cols: usize,
}

#[derive(Clone, Debug)]
pub struct TerminalFindState {
    pub open: bool,
    pub query: TextEdit,
    pub cached_tab_id: String,
    pub cached_gen: u64,
    pub cached_query: String,
    cached_display_offset: usize,
    pub matches: Vec<SearchMatch>,
    pub active_index: usize,
    pub capped: bool,
}

impl Default for TerminalFindState {
    fn default() -> Self {
        Self {
            open: false,
            query: TextEdit::new(""),
            cached_tab_id: String::new(),
            cached_gen: u64::MAX,
            cached_query: String::new(),
            cached_display_offset: usize::MAX,
            matches: Vec::new(),
            active_index: 0,
            capped: false,
        }
    }
}

impl TerminalFindState {
    pub fn open_with_seed(&mut self, seed: Option<String>) {
        self.open = true;
        if let Some(s) = seed
            && !s.contains('\n')
            && !s.trim().is_empty()
            && s.len() <= 160
        {
            self.query = TextEdit::new(s);
            self.invalidate();
        }
    }

    pub fn close(&mut self) {
        self.open = false;
    }

    pub fn invalidate(&mut self) {
        self.cached_gen = u64::MAX;
        self.cached_display_offset = usize::MAX;
    }

    pub fn needs_refresh(
        &self,
        tab_id: &str,
        content_revision: u64,
        display_offset: usize,
    ) -> bool {
        if self.cached_tab_id != tab_id
            || self.cached_gen != content_revision
            || self.cached_query != self.query.text
        {
            return true;
        }
        // Only re-scan on scroll when the 200-match cap was hit so visible viewport rows
        // always stay prioritized.
        self.capped && self.cached_display_offset != display_offset
    }

    pub fn refresh_if_needed(
        &mut self,
        tab_id: &str,
        content_revision: u64,
        emu: &TerminalEmulator,
    ) {
        let display_offset = emu.display_offset();
        if !self.needs_refresh(tab_id, content_revision, display_offset) {
            return;
        }
        let same_search = self.cached_tab_id == tab_id && self.cached_query == self.query.text;
        let prev_active = same_search
            .then(|| self.matches.get(self.active_index).cloned())
            .flatten();

        self.cached_tab_id = tab_id.to_string();
        self.cached_gen = content_revision;
        self.cached_query = self.query.text.clone();
        self.cached_display_offset = display_offset;

        if self.query.text.trim().is_empty() {
            self.matches.clear();
            self.active_index = 0;
            self.capped = false;
            return;
        }
        let (matches, capped) = emu.search_all(&self.query.text, MAX_TERMINAL_FIND_MATCHES);
        self.matches = matches;
        self.capped = capped;
        if self.matches.is_empty() {
            self.active_index = 0;
        } else if let Some(prev) = prev_active {
            self.active_index = self
                .matches
                .iter()
                .position(|m| *m == prev)
                .unwrap_or_else(|| {
                    self.matches
                        .partition_point(|m| (m.grid_line, m.col) < (prev.grid_line, prev.col))
                        .min(self.matches.len().saturating_sub(1))
                });
        } else {
            self.active_index = 0;
        }
    }

    pub fn find_next(&mut self, emu: &mut TerminalEmulator) {
        if self.matches.is_empty() {
            return;
        }
        self.active_index = (self.active_index + 1) % self.matches.len();
        if let Some(m) = self.matches.get(self.active_index) {
            emu.scroll_to_grid_line(m.grid_line);
        }
    }

    pub fn find_prev(&mut self, emu: &mut TerminalEmulator) {
        if self.matches.is_empty() {
            return;
        }
        self.active_index = if self.active_index == 0 {
            self.matches.len() - 1
        } else {
            self.active_index - 1
        };
        if let Some(m) = self.matches.get(self.active_index) {
            emu.scroll_to_grid_line(m.grid_line);
        }
    }

    pub fn active_match(&self) -> Option<&SearchMatch> {
        self.matches.get(self.active_index)
    }

    pub fn status_label(&self) -> String {
        if self.query.text.trim().is_empty() {
            return String::new();
        }
        if self.matches.is_empty() {
            return "no matches".to_string();
        }
        let plus = if self.capped { "+" } else { "" };
        format!("{}/{}{plus}", self.active_index + 1, self.matches.len())
    }
}

pub fn find_overlay<S: 'static>(
    find: &TerminalFindState,
    viewport_w: f32,
    p: SeltPalette,
    get_find_mut: FindEditHook<S>,
    on_step: FindStepHook<S>,
    on_close: FindCloseHook<S>,
) -> Option<El> {
    find_overlay_with_prefix(find, viewport_w, p, get_find_mut, on_step, on_close, "")
}

#[allow(clippy::too_many_arguments)]
pub fn find_overlay_with_prefix<S: 'static>(
    find: &TerminalFindState,
    viewport_w: f32,
    p: SeltPalette,
    get_find_mut: FindEditHook<S>,
    on_step: FindStepHook<S>,
    on_close: FindCloseHook<S>,
    key_prefix: &str,
) -> Option<El> {
    if !find.open {
        return None;
    }
    let pk = |name: &str| crate::view::prefixed_key(key_prefix, name);
    let status = find.status_label();
    let on_enter_step = on_step.clone();
    let on_change = on_step.clone();
    let on_prev = on_step.clone();
    let on_next = on_step;
    let on_key_close = on_close.clone();
    let bar_w = 320.0f32.min((viewport_w - 16.0).max(200.0));
    let left = (viewport_w - bar_w - 8.0).max(8.0);

    Some(
        row()
            .key(pk("terminal-find-bar"))
            .absolute(left, 8.0)
            .w(bar_w)
            .h(34.0)
            .px(space::S2)
            .center_y()
            .gap(4.0)
            .radius(radius::MD)
            .continuous_corners()
            .clip_rounded(radius::MD)
            .fill(p.bg_panel)
            .border(1.0, p.border.alpha(0.7))
            .on_key_preview(move |s: &mut S, ev, tx| {
                if matches!(ev.key, Key::Enter) {
                    on_enter_step(s, if ev.mods.shift { -1 } else { 1 }, tx);
                    return true;
                }
                if matches!(ev.key, Key::Escape) {
                    on_key_close(s, tx);
                    return true;
                }
                false
            })
            .child(
                text_input(&find.query, TextStyle::new(12.0, 400.0))
                    .key(pk("terminal-find-input"))
                    .label("Find in terminal")
                    .single_line()
                    .align_y(Align::Center)
                    .grow(1.0)
                    .min_w(120.0)
                    .h(24.0)
                    .px(space::S2)
                    .radius(radius::SM)
                    .fill(p.bg)
                    .border(1.0, p.border)
                    .color(p.text)
                    .placeholder("Find…", p.text_dim)
                    .on_edit(move |s: &mut S| get_find_mut(s))
                    .on_input_change(move |s: &mut S, tx: &mut Tx| on_change(s, 0, tx)),
            )
            .child(
                text(status)
                    .font(type_::LABEL)
                    .color(p.text_dim)
                    .min_w(44.0),
            )
            .child(find_nav_btn(
                pk("terminal-find-prev"),
                "↑",
                "Previous match",
                p,
                move |s, tx| {
                    on_prev(s, -1, tx);
                },
            ))
            .child(find_nav_btn(
                pk("terminal-find-next"),
                "↓",
                "Next match",
                p,
                move |s, tx| {
                    on_next(s, 1, tx);
                },
            ))
            .child(find_nav_btn(
                pk("terminal-find-close"),
                "×",
                "Close find",
                p,
                move |s, tx| on_close(s, tx),
            )),
    )
}

fn find_nav_btn<S: 'static>(
    key: String,
    glyph: &'static str,
    label: &'static str,
    p: SeltPalette,
    on_press: impl Fn(&mut S, &mut Tx) + 'static,
) -> El {
    el().key(key)
        .role("button")
        .label(label)
        .focusable(true)
        .size(22.0, 22.0)
        .center()
        .radius(radius::SM)
        .cursor(Cursor::Pointer)
        .fill(Color::TRANSPARENT)
        .hover(p.bg_hover)
        .on_press(on_press)
        .child(
            text(glyph)
                .font(type_::LABEL)
                .color(p.text_dim)
                .a11y_hidden(),
        )
}
