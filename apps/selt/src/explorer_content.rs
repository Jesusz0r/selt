//! Persistent Explorer content-search results drawer.
//!
//! 1:1 port of `v0.1.80:src/components/explorer-content.ts`.

use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;

use rune::tok::{TextStyle, radius, space};
use rune::{Color, Cursor, El, Key, KeyEvent, ScrollSpec, Tx, col, el, row, text};
use selt_runtime::search::{ContentMatch, content_search};

use crate::bg_ops::LatestJobWorker;
use crate::theme::SeltPalette;

pub const MAX_EXPLORER_CONTENT_HITS: usize = 200;

type BgContentSearchMsg = (u64, String, bool, Result<Vec<ContentMatch>, String>);

struct ExplorerContentJob {
    generation: u64,
    root: PathBuf,
    pattern: String,
    use_regex: bool,
}

fn run_explorer_content_job(job: ExplorerContentJob) -> BgContentSearchMsg {
    let res = content_search(
        &job.root,
        &job.pattern,
        job.use_regex,
        MAX_EXPLORER_CONTENT_HITS + 1,
    );
    (job.generation, job.pattern, job.use_regex, res)
}

#[derive(Debug)]
pub(crate) struct ExplorerContentState {
    pub(crate) pattern: String,
    pub(crate) use_regex: bool,
    pub(crate) hits: Vec<ContentMatch>,
    pub(crate) truncated: bool,
    pub(crate) error: Option<String>,
    pub(crate) selected_hit: usize,
    pub(crate) generation: u64,
    pub(crate) searching: bool,
    bg_worker: LatestJobWorker<ExplorerContentJob, BgContentSearchMsg>,
}

impl Default for ExplorerContentState {
    fn default() -> Self {
        Self {
            pattern: String::new(),
            use_regex: false,
            hits: Vec::new(),
            truncated: false,
            error: None,
            selected_hit: 0,
            generation: 0,
            searching: false,
            bg_worker: LatestJobWorker::new("selt-bg-explorer-search", run_explorer_content_job),
        }
    }
}

impl ExplorerContentState {
    pub(crate) fn is_visible(&self) -> bool {
        !self.pattern.is_empty() || self.error.is_some()
    }

    pub(crate) fn show(
        &mut self,
        pattern: String,
        use_regex: bool,
        hits: Vec<ContentMatch>,
        truncated: bool,
        error: Option<String>,
    ) {
        self.pattern = pattern;
        self.use_regex = use_regex;
        self.hits = hits;
        self.truncated = truncated;
        self.error = error;
        self.selected_hit = 0;
        self.searching = false;
    }

    pub(crate) fn clear(&mut self) {
        self.pattern.clear();
        self.use_regex = false;
        self.hits.clear();
        self.truncated = false;
        self.error = None;
        self.selected_hit = 0;
        self.searching = false;
        self.bg_worker.cancel();
        self.generation = self.generation.wrapping_add(1);
    }

    pub(crate) fn rerun_with_waker(
        &mut self,
        root: &Path,
        waker: Option<Arc<dyn Fn() + Send + Sync>>,
    ) {
        if self.pattern.trim().is_empty() {
            return;
        }
        let pattern = self.pattern.clone();
        let use_regex = self.use_regex;
        if let Some(wake) = waker {
            self.generation = self.generation.wrapping_add(1);
            let generation = self.generation;
            self.searching = self.bg_worker.submit(
                ExplorerContentJob {
                    generation,
                    root: root.to_path_buf(),
                    pattern,
                    use_regex,
                },
                wake,
            );
            return;
        }
        match content_search(root, &pattern, use_regex, MAX_EXPLORER_CONTENT_HITS + 1) {
            Ok(mut matches) => {
                let truncated = matches.len() > MAX_EXPLORER_CONTENT_HITS;
                if truncated {
                    matches.truncate(MAX_EXPLORER_CONTENT_HITS);
                }
                self.show(pattern, use_regex, matches, truncated, None);
            }
            Err(err) => {
                self.show(pattern, use_regex, Vec::new(), false, Some(err));
            }
        }
    }

    pub(crate) fn poll_bg(&mut self) -> bool {
        let mut latest = None;
        for msg in self.bg_worker.drain() {
            if msg.0 == self.generation {
                latest = Some(msg);
            }
        }
        if !self.bg_worker.is_active() {
            self.searching = false;
        }
        if let Some((_, pattern, use_regex, res)) = latest {
            match res {
                Ok(mut matches) => {
                    let truncated = matches.len() > MAX_EXPLORER_CONTENT_HITS;
                    if truncated {
                        matches.truncate(MAX_EXPLORER_CONTENT_HITS);
                    }
                    self.show(pattern, use_regex, matches, truncated, None);
                }
                Err(err) => {
                    self.show(pattern, use_regex, Vec::new(), false, Some(err));
                }
            }
            return true;
        }
        false
    }

    pub(crate) fn handle_key(&mut self, ev: &KeyEvent) -> Option<Option<(String, usize, usize)>> {
        if !self.is_visible() || self.hits.is_empty() {
            return None;
        }
        match &ev.key {
            Key::Down => {
                if self.selected_hit + 1 < self.hits.len() {
                    self.selected_hit += 1;
                }
                Some(None)
            }
            Key::Up => {
                self.selected_hit = self.selected_hit.saturating_sub(1);
                Some(None)
            }
            Key::Home => {
                self.selected_hit = 0;
                Some(None)
            }
            Key::End => {
                self.selected_hit = self.hits.len().saturating_sub(1);
                Some(None)
            }
            Key::Enter => self
                .hits
                .get(self.selected_hit)
                .map(|h| Some((h.rel_path.clone(), h.line, h.col))),
            Key::Text(s) if s == " " => self
                .hits
                .get(self.selected_hit)
                .map(|h| Some((h.rel_path.clone(), h.line, h.col))),
            _ => None,
        }
    }
}

pub(crate) type ContentTxHook<S> = Rc<dyn Fn(&mut S, &mut Tx)>;
pub(crate) type ContentHitHook<S> = Rc<dyn Fn(&mut S, usize, String, usize, usize, &mut Tx)>;
pub(crate) type ContentKeyHook<S> = Rc<dyn Fn(&mut S, &KeyEvent, &mut Tx) -> bool>;

#[derive(Clone)]
pub(crate) struct ExplorerContentHooks<S: 'static> {
    pub(crate) on_open_hit: ContentHitHook<S>,
    pub(crate) on_rerun: ContentTxHook<S>,
    pub(crate) on_clear: ContentTxHook<S>,
    pub(crate) on_key: ContentKeyHook<S>,
}

fn mini_btn<S: 'static>(
    key: &'static str,
    glyph: &'static str,
    label: &'static str,
    p: SeltPalette,
    on_press: ContentTxHook<S>,
) -> El {
    el().key(key)
        .role("button")
        .label(label)
        .focusable(true)
        .size(20.0, 20.0)
        .center()
        .radius(4.0)
        .cursor(Cursor::Pointer)
        .fill(Color::TRANSPARENT)
        .hover(p.bg_hover)
        .on_press(move |s: &mut S, tx: &mut Tx| on_press(s, tx))
        .child(
            text(glyph)
                .font(TextStyle::new(10.5, 500.0))
                .color(p.text_dim)
                .a11y_hidden(),
        )
}

pub(crate) fn explorer_content_section<S: 'static>(
    state: &ExplorerContentState,
    p: SeltPalette,
    hooks: &ExplorerContentHooks<S>,
) -> Option<El> {
    if !state.is_visible() {
        return None;
    }

    let title_text = if state.searching {
        format!("Searching for \"{}\"…", state.pattern)
    } else if state.error.is_some() {
        format!("Could not search for \"{}\"", state.pattern)
    } else {
        let count = state.hits.len();
        let noun = if count == 1 { "match" } else { "matches" };
        let suffix = if state.truncated { " (truncated)" } else { "" };
        format!("{count} {noun} for \"{}\"{suffix}", state.pattern)
    };

    let mut list = col()
        .key("explorer-content-results")
        .role("list")
        .label("Content search results")
        .focusable(true)
        .focus_on_press()
        .w_full()
        .max_h(240.0)
        .gap(1.0)
        .scroll(ScrollSpec::default())
        .on_key({
            let on_key = hooks.on_key.clone();
            move |s: &mut S, ev, tx| on_key(s, ev, tx)
        });

    if let Some(err) = &state.error {
        list = list.child(
            el().w_full().px(6.0).py(4.0).child(
                text(err.clone())
                    .font(TextStyle::new(11.0, 400.0))
                    .color(p.red),
            ),
        );
    } else if state.hits.is_empty() {
        let note = if state.truncated {
            "No matches in the files searched. Results were cut short — refine and try again."
                .to_string()
        } else {
            format!("No matches for \"{}\".", state.pattern)
        };
        list = list.child(
            el().w_full().px(6.0).py(4.0).child(
                text(note)
                    .font(TextStyle::new(11.0, 400.0))
                    .color(p.text_dim),
            ),
        );
    } else {
        let mut current_file: Option<&str> = None;
        let mono_line = TextStyle::new(10.5, 500.0).mono();
        let mono_code = TextStyle::new(11.5, 400.0).mono();
        for (idx, hit) in state.hits.iter().enumerate() {
            if current_file != Some(hit.rel_path.as_str()) {
                current_file = Some(hit.rel_path.as_str());
                list = list.child(
                    el().w_full().px(6.0).pt(4.0).pb(2.0).child(
                        text(hit.rel_path.clone())
                            .font(TextStyle::new(11.0, 600.0))
                            .color(p.text_dim)
                            .truncate(),
                    ),
                );
            }
            let selected = idx == state.selected_hit;
            let rel = hit.rel_path.clone();
            let line = hit.line;
            let col_num = hit.col;
            let on_open = hooks.on_open_hit.clone();
            let preview = if hit.preview.is_empty() {
                "(empty line)".to_string()
            } else {
                hit.preview.clone()
            };
            list = list.child(
                row()
                    .key(format!("explorer-content-hit-{idx}"))
                    .role("button")
                    .label(format!("{}:{}:{}", hit.rel_path, line, col_num))
                    .checked(selected)
                    .focusable(true)
                    .w_full()
                    .h(22.0)
                    .px(8.0)
                    .center_y()
                    .gap(6.0)
                    .radius(4.0)
                    .cursor(Cursor::Pointer)
                    .fill(if selected {
                        p.accent.alpha(0.14)
                    } else {
                        Color::TRANSPARENT
                    })
                    .hover(p.bg_hover)
                    .on_press(move |s: &mut S, tx: &mut Tx| {
                        on_open(s, idx, rel.clone(), line, col_num, tx);
                    })
                    .child(
                        text(line.to_string())
                            .font(mono_line)
                            .color(p.accent)
                            .a11y_hidden(),
                    )
                    .child(
                        text(preview)
                            .font(mono_code)
                            .color(p.text)
                            .grow(1.0)
                            .min_w(0.0)
                            .truncate()
                            .a11y_hidden(),
                    ),
            );
        }
        if state.truncated {
            list = list.child(
                el().w_full().px(6.0).py(4.0).child(
                    text("More matches exist — refine to narrow.")
                        .font(TextStyle::new(10.5, 400.0))
                        .color(p.text_dim),
                ),
            );
        }
    }

    Some(
        col()
            .key("explorer-content")
            .w_full()
            .gap(4.0)
            .padding(6.0)
            .radius(radius::MD)
            .continuous_corners()
            .clip_rounded(radius::MD)
            .fill(p.bg_panel)
            .border(1.0, p.border.alpha(0.55))
            .child(
                row()
                    .w_full()
                    .center_y()
                    .justify_between()
                    .gap(space::S1)
                    .child(
                        text(title_text)
                            .font(TextStyle::new(10.5, 600.0))
                            .color(p.text_dim)
                            .grow(1.0)
                            .min_w(0.0)
                            .truncate(),
                    )
                    .child(mini_btn(
                        "explorer-content-rerun",
                        "↻",
                        "Rerun content search",
                        p,
                        hooks.on_rerun.clone(),
                    ))
                    .child(mini_btn(
                        "explorer-content-clear",
                        "✕",
                        "Clear content search results",
                        p,
                        hooks.on_clear.clone(),
                    )),
            )
            .child(list),
    )
}
