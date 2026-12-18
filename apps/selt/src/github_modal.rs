//! Interactive GitHub Issue / PR Intake modal (`v0.1.80:src/components/github-intake-modal.ts`).
//!
//! Fetches bounded issue/PR metadata off the UI thread, previews title/body and
//! extracted checklist items, supports custom instructions, and routes either
//! to the active Agent terminal or directly into the Plan Board.

use rune::tok::{TextStyle, radius, space, type_};
use rune::{Align, Cursor, El, ScrollSpec, TextEdit, Tx, col, el, row, spacer, text, text_input};
use selt_runtime::github::{GithubIntakeResult, resolve_repo_for_root, spawn_github_intake};
use selt_runtime::plan_board::{PlanTaskSource, parse_plan_tasks};
use selt_shared::github_ref::parse_github_ref_or_url;

use crate::app::{ActiveModal, ActivePane, AppState};
use crate::theme::SeltPalette;

pub(crate) struct GithubModalState {
    pub(crate) ref_input: TextEdit,
    pub(crate) note_input: TextEdit,
    pub(crate) loading: bool,
    pub(crate) error: Option<String>,
    pub(crate) fetched: Option<GithubIntakeResult>,
    pub(crate) selected_items: Vec<bool>,
}

impl Default for GithubModalState {
    fn default() -> Self {
        Self {
            ref_input: TextEdit::new(""),
            note_input: TextEdit::new(""),
            loading: false,
            error: None,
            fetched: None,
            selected_items: Vec::new(),
        }
    }
}

impl AppState {
    pub(crate) fn open_github_modal(&mut self, initial_ref: Option<&str>, tx: &mut Tx) {
        self.set_active_modal(ActiveModal::Github);
        self.github_modal.error = None;
        self.github_modal.loading = false;
        self.github_modal.fetched = None;
        self.github_modal.selected_items.clear();
        self.github_intake_rx = None;
        if let Some(raw) = initial_ref {
            self.github_modal.ref_input = TextEdit::new(raw);
            self.fetch_github_modal();
        } else {
            tx.focus("github-ref-input", false);
        }
    }

    pub(crate) fn close_github_modal(&mut self) {
        if self.active_modal == ActiveModal::Github {
            self.active_modal = ActiveModal::None;
        }
        self.github_modal.ref_input.focused = false;
        self.github_modal.note_input.focused = false;
        self.github_modal.loading = false;
        self.github_intake_rx = None;
    }

    pub(crate) fn fetch_github_modal(&mut self) {
        let raw = self.github_modal.ref_input.text.trim().to_string();
        if raw.is_empty() {
            self.github_modal.error = Some("Enter a GitHub URL or owner/repo#123".into());
            return;
        }
        let default_repo = self
            .active_root()
            .and_then(|root| resolve_repo_for_root(&root));
        let parsed = match parse_github_ref_or_url(&raw, default_repo.as_ref()) {
            Ok(p) => p,
            Err(err) => {
                self.github_modal.error = Some(err);
                return;
            }
        };
        self.last_github_ref = Some(parsed.short_label());
        self.github_modal.error = None;
        self.github_modal.fetched = None;
        self.github_modal.selected_items.clear();
        self.github_modal.loading = true;
        self.github_intake_rx = Some(spawn_github_intake(parsed, self.bg_wake.clone()));
    }

    pub(crate) fn apply_github_intake_result(&mut self, res: GithubIntakeResult) {
        self.github_modal.loading = false;
        self.github_modal.selected_items = vec![true; res.checklist_items.len()];
        self.github_modal.fetched = Some(res);
    }

    pub(crate) fn send_github_modal_to_terminal(&mut self) {
        let Some(res) = self.github_modal.fetched.clone() else {
            return;
        };
        let note = self.github_modal.note_input.text.trim();
        let draft = if note.is_empty() {
            res.draft
        } else {
            format!("{}\n\nAdditional instruction: {note}", res.draft)
        };
        if self.bg_wake.is_some() && self.terminals.tabs.is_empty() {
            let cwd = self.default_terminal_cwd();
            let _ = self.terminals.spawn_shell(cwd);
        }
        self.last_preview_draft = Some(draft.clone());
        self.terminals.send_paste(&draft);
        self.terminal_fullscreen = false;
        self.show_terminal = true;
        self.active_pane = ActivePane::Terminal;
        self.close_github_modal();
        self.github_modal.note_input = TextEdit::new("");
        self.status_message = Some(format!("Sent GitHub {} to terminal", res.reference_label));
    }

    pub(crate) fn import_github_modal_to_plan_board(&mut self) {
        let Some(res) = self.github_modal.fetched.clone() else {
            return;
        };
        let selected: Vec<String> = res
            .checklist_items
            .iter()
            .enumerate()
            .filter(|(i, _)| {
                self.github_modal
                    .selected_items
                    .get(*i)
                    .copied()
                    .unwrap_or(true)
            })
            .map(|(_, text)| text.clone())
            .collect();
        let lines: Vec<String> = if selected.is_empty() {
            vec![format!("- {}: {}", res.reference_label, res.title)]
        } else {
            selected.into_iter().map(|s| format!("- {s}")).collect()
        };
        let md = format!("## Plan\n{}", lines.join("\n"));
        let root = self.active_root();
        let mut parsed = parse_plan_tasks(&md, root.as_deref());
        let kind_path = if res.kind_label.eq_ignore_ascii_case("pr")
            || res.kind_label.eq_ignore_ascii_case("pull")
            || res.kind_label.eq_ignore_ascii_case("pull request")
        {
            "pull"
        } else {
            "issues"
        };
        let url = match res.reference_label.split_once('#') {
            Some((repo, num)) => format!("https://github.com/{repo}/{kind_path}/{num}"),
            None => format!("https://github.com/{}", res.reference_label),
        };
        let src = PlanTaskSource {
            kind: res.kind_label.to_ascii_lowercase(),
            ref_id: res.reference_label.clone(),
            url,
        };
        for task in &mut parsed {
            task.source = Some(src.clone());
        }
        let added = parsed.len();
        self.close_github_modal();
        self.open_plan_board_panel();
        self.plan_board_ui.tasks.extend(parsed);
        self.persist_plan_file();
        self.status_message = Some(format!(
            "Imported {added} task(s) from {} to Plan Board",
            res.reference_label
        ));
    }
}

pub(crate) fn github_intake_overlay(state: &AppState, p: SeltPalette) -> Option<El> {
    if state.active_modal != ActiveModal::Github {
        return None;
    }
    let mono = TextStyle::new(11.5, 400.0).mono();
    let mut body = col().w_full().gap(10.0).child(
        row()
            .w_full()
            .center_y()
            .gap(6.0)
            .child(
                text_input(&state.github_modal.ref_input, mono)
                    .key("github-ref-input")
                    .label("GitHub Issue or PR reference")
                    .single_line()
                    .align_y(Align::Center)
                    .grow(1.0)
                    .min_w(180.0)
                    .h(28.0)
                    .px(8.0)
                    .radius(radius::SM)
                    .fill(p.bg)
                    .border(1.0, p.border)
                    .color(p.text)
                    .placeholder("owner/repo#123 or https://github.com/…", p.text_dim)
                    .on_edit(|s: &mut AppState| &mut s.github_modal.ref_input)
                    .on_submit(|s: &mut AppState, _| s.fetch_github_modal()),
            )
            .child(
                el().key("github-fetch-btn")
                    .role("button")
                    .label("Fetch GitHub item")
                    .focusable(true)
                    .h(28.0)
                    .px(12.0)
                    .center()
                    .radius(radius::SM)
                    .cursor(Cursor::Pointer)
                    .fill(p.accent.alpha(0.16))
                    .hover(p.accent.alpha(0.26))
                    .border(1.0, p.accent)
                    .on_press(|s: &mut AppState| s.fetch_github_modal())
                    .child(
                        text(if state.github_modal.loading {
                            "Fetching…"
                        } else {
                            "Fetch"
                        })
                        .font(type_::LABEL)
                        .color(p.accent)
                        .a11y_hidden(),
                    ),
            ),
    );

    if let Some(err) = &state.github_modal.error {
        body = body.child(text(err.clone()).font(type_::BODY).color(p.red));
    }

    let mut import_count = 0usize;
    if let Some(res) = &state.github_modal.fetched {
        let checked_count = state
            .github_modal
            .selected_items
            .iter()
            .filter(|&&b| b)
            .count();
        import_count = if res.checklist_items.is_empty() {
            1
        } else {
            checked_count.max(1)
        };
        let mut preview = col()
            .key("github-preview-card")
            .w_full()
            .max_h(220.0)
            .padding(10.0)
            .gap(6.0)
            .radius(radius::MD)
            .fill(p.bg)
            .border(1.0, p.border)
            .scroll(ScrollSpec::default())
            .child(
                row()
                    .w_full()
                    .center_y()
                    .gap(6.0)
                    .child(
                        el().px(6.0)
                            .h(18.0)
                            .center()
                            .radius(4.0)
                            .fill(p.accent.alpha(0.16))
                            .child(text(res.kind_label.clone()).font(mono).color(p.accent)),
                    )
                    .child(
                        text(res.reference_label.clone())
                            .font(mono)
                            .color(p.text_dim),
                    ),
            )
            .child(
                text(res.title.clone())
                    .font(TextStyle::new(12.5, 600.0))
                    .color(p.text),
            );
        if !res.checklist_items.is_empty() {
            for (idx, item) in res.checklist_items.iter().enumerate() {
                let checked = state
                    .github_modal
                    .selected_items
                    .get(idx)
                    .copied()
                    .unwrap_or(true);
                preview = preview.child(
                    row()
                        .key(format!("github-check-{idx}"))
                        .role("button")
                        .label(format!("Toggle checklist item {}", idx + 1))
                        .focusable(true)
                        .w_full()
                        .center_y()
                        .gap(6.0)
                        .py(2.0)
                        .px(4.0)
                        .radius(radius::SM)
                        .cursor(Cursor::Pointer)
                        .hover(p.bg_hover)
                        .on_press(move |s: &mut AppState| {
                            if let Some(flag) = s.github_modal.selected_items.get_mut(idx) {
                                *flag = !*flag;
                            }
                        })
                        .child(
                            text(if checked { "[x]" } else { "[ ]" })
                                .font(mono)
                                .color(if checked { p.green } else { p.text_dim })
                                .a11y_hidden(),
                        )
                        .child(
                            text(item.clone())
                                .font(type_::BODY)
                                .color(p.text)
                                .truncate()
                                .a11y_hidden(),
                        ),
                );
            }
        } else if !res.body_preview.is_empty() {
            let snippet: String = res.body_preview.chars().take(360).collect();
            preview = preview.child(text(snippet).font(type_::BODY).color(p.text_dim));
        }
        body = body.child(preview).child(
            text_input(&state.github_modal.note_input, mono)
                .key("github-note-input")
                .label("Optional instruction")
                .single_line()
                .align_y(Align::Center)
                .w_full()
                .h(26.0)
                .px(8.0)
                .radius(radius::SM)
                .fill(p.bg)
                .border(1.0, p.border)
                .color(p.text)
                .placeholder("Optional instruction for the agent…", p.text_dim)
                .on_edit(|s: &mut AppState| &mut s.github_modal.note_input),
        );
    }

    let has_result = state.github_modal.fetched.is_some();
    let footer = row()
        .w_full()
        .center_y()
        .gap(8.0)
        .child(spacer())
        .child(
            el().key("github-close-btn")
                .role("button")
                .label("Close GitHub intake")
                .focusable(true)
                .h(28.0)
                .px(space::S3)
                .center()
                .radius(radius::SM)
                .cursor(Cursor::Pointer)
                .fill(p.bg_raised)
                .hover(p.bg_hover)
                .border(1.0, p.border)
                .on_press(|s: &mut AppState| s.close_github_modal())
                .child(
                    text("Cancel")
                        .font(type_::LABEL)
                        .color(p.text)
                        .a11y_hidden(),
                ),
        )
        .child({
            let mut btn = el()
                .key("github-import-plan-btn")
                .role("button")
                .label("Import to Plan Board")
                .focusable(has_result)
                .h(28.0)
                .px(space::S3)
                .center()
                .radius(radius::SM)
                .fill(if has_result {
                    p.green.alpha(0.16)
                } else {
                    p.bg_raised
                })
                .border(1.0, if has_result { p.green } else { p.border })
                .child(
                    text(if import_count > 0 {
                        format!("Import {import_count} to Plan Board")
                    } else {
                        "Import to Plan Board".into()
                    })
                    .font(type_::LABEL)
                    .color(if has_result { p.green } else { p.text_dim })
                    .a11y_hidden(),
                );
            if has_result {
                btn = btn
                    .cursor(Cursor::Pointer)
                    .hover(p.green.alpha(0.26))
                    .on_press(|s: &mut AppState| s.import_github_modal_to_plan_board());
            }
            btn
        })
        .child({
            let mut btn = el()
                .key("github-send-btn")
                .role("button")
                .label("Send to Agent Terminal")
                .focusable(has_result)
                .h(28.0)
                .px(space::S3)
                .center()
                .radius(radius::SM)
                .fill(if has_result {
                    p.accent.alpha(0.18)
                } else {
                    p.bg_raised
                })
                .border(1.0, if has_result { p.accent } else { p.border })
                .child(
                    text("Send to Terminal")
                        .font(type_::LABEL)
                        .color(if has_result { p.accent } else { p.text_dim })
                        .a11y_hidden(),
                );
            if has_result {
                btn = btn
                    .cursor(Cursor::Pointer)
                    .hover(p.accent.alpha(0.28))
                    .on_press(|s: &mut AppState| s.send_github_modal_to_terminal());
            }
            btn
        });

    let card = col()
        .key("github-intake-modal")
        .role("dialog")
        .label("Import from GitHub")
        .w(540.0)
        .padding(16.0)
        .gap(12.0)
        .radius(10.0)
        .fill(p.bg_panel)
        .border(1.0, p.border)
        .child(
            text("Import from GitHub")
                .font(TextStyle::new(14.0, 600.0))
                .color(p.text),
        )
        .child(body)
        .child(footer);

    Some(
        el().key("github-intake-backdrop")
            .absolute(0.0, 0.0)
            .w_full()
            .h_full()
            .center()
            .fill(p.bg.alpha(0.65))
            .child(
                card.modal_tx(true, |s: &mut AppState, _| s.close_github_modal())
                    .modal_scope("app-modal-host"),
            ),
    )
}
