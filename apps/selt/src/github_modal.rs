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
        self.set_terminal_fullscreen(false);
        self.preview_expanded_hid_terminal = false;
        self.show_terminal = true;
        self.active_pane = ActivePane::Terminal;
        self.close_github_modal();
        self.github_modal.note_input = TextEdit::new("");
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
        self.close_github_modal();
        self.open_plan_board_panel();
        self.plan_board_ui.tasks.extend(parsed);
        self.persist_plan_file();
    }
}

pub(crate) fn github_intake_overlay(state: &AppState, p: SeltPalette) -> Option<El> {
    if state.active_modal != ActiveModal::Github {
        return None;
    }
    let mono = TextStyle::new(11.5, 400.0).mono();
    let header = row()
        .key("github-modal-header")
        .w_full()
        .h(42.0)
        .px(16.0)
        .center_y()
        .gap(10.0)
        .fill(p.bg_panel)
        .border_sides([0.0, 0.0, 1.0, 0.0], p.border.alpha(0.55))
        .child(
            text("Import from GitHub")
                .font(TextStyle::new(13.0, 600.0))
                .color(p.text)
                .shrink_by(0.0),
        )
        .child(spacer())
        .child(
            el().key("github-modal-close")
                .role("button")
                .label("Close GitHub intake")
                .focusable(true)
                .size(24.0, 24.0)
                .shrink_by(0.0)
                .center()
                .radius(6.0)
                .cursor(Cursor::Pointer)
                .hover(p.bg_hover)
                .on_press(|s: &mut AppState| s.close_github_modal())
                .child(
                    text("×")
                        .font(TextStyle::new(15.0, 400.0))
                        .color(p.text_dim)
                        .a11y_hidden(),
                ),
        );

    let mut body = col()
        .key("github-modal-body")
        .w_full()
        .padding(16.0)
        .gap(12.0)
        .child(
            row()
                .key("github-ref-row")
                .w_full()
                .center_y()
                .gap(8.0)
                .child(
                    text_input(&state.github_modal.ref_input, mono)
                        .key("github-ref-input")
                        .label("GitHub Issue or PR reference")
                        .single_line()
                        .align_y(Align::Center)
                        .grow(1.0)
                        .min_w(180.0)
                        .h(30.0)
                        .px(10.0)
                        .radius(radius::SM)
                        .fill(p.bg_panel)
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
                        .h(30.0)
                        .px(12.0)
                        .shrink_by(0.0)
                        .center()
                        .radius(radius::SM)
                        .cursor(Cursor::Pointer)
                        .fill(p.accent.alpha(0.16))
                        .hover(p.accent.alpha(0.26))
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
        body = body.child(
            row()
                .key("github-error-card")
                .w_full()
                .min_w(0.0)
                .items_start()
                .gap(8.0)
                .px(12.0)
                .py(8.0)
                .radius(radius::MD)
                .continuous_corners()
                .clip_rounded(radius::MD)
                .fill(p.red.alpha(0.08))
                .border(1.0, p.red.alpha(0.35))
                .child(
                    text(err.clone())
                        .font(TextStyle::new(12.0, 400.0))
                        .color(p.red)
                        .grow(1.0)
                        .shrink_by(1.0)
                        .min_w(0.0)
                        .wrap_anywhere(),
                )
                .child(crate::copy_button::copy_icon_button::<AppState>(
                    "github-error-copy",
                    "Copy error",
                    err.clone(),
                    p,
                )),
        );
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
            .min_w(0.0)
            .max_h(240.0)
            .radius(radius::MD)
            .continuous_corners()
            .clip_rounded(radius::MD)
            .fill(p.bg_panel)
            .border(1.0, p.border.alpha(0.55))
            .scroll(ScrollSpec::default())
            .child(
                col()
                    .key("github-preview-header")
                    .w_full()
                    .px(12.0)
                    .py(10.0)
                    .gap(6.0)
                    .child(
                        row()
                            .w_full()
                            .center_y()
                            .gap(6.0)
                            .child(
                                el().px(6.0)
                                    .h(18.0)
                                    .shrink_by(0.0)
                                    .center()
                                    .radius(4.0)
                                    .fill(p.accent.alpha(0.14))
                                    .child(
                                        text(res.kind_label.clone())
                                            .font(TextStyle::new(11.0, 500.0).mono())
                                            .color(p.accent),
                                    ),
                            )
                            .child(
                                text(res.reference_label.clone())
                                    .font(mono)
                                    .color(p.text_dim)
                                    .min_w(0.0)
                                    .truncate(),
                            ),
                    )
                    .child(
                        text(res.title.clone())
                            .font(TextStyle::new(12.5, 600.0))
                            .color(p.text)
                            .wrap_anywhere(),
                    ),
            );
        if !res.checklist_items.is_empty() {
            preview = preview.child(
                el().key("github-preview-list-sep")
                    .w_full()
                    .h(1.0)
                    .fill(p.border.alpha(0.45)),
            );
            for (idx, item) in res.checklist_items.iter().enumerate() {
                if idx > 0 {
                    preview = preview.child(
                        el().key(format!("github-check-sep-{idx}"))
                            .w_full()
                            .h(1.0)
                            .fill(p.border.alpha(0.45)),
                    );
                }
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
                        .gap(8.0)
                        .px(12.0)
                        .py(7.0)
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
                                .shrink_by(0.0)
                                .a11y_hidden(),
                        )
                        .child(
                            text(item.clone())
                                .font(TextStyle::new(12.0, 400.0))
                                .color(p.text.alpha(0.92))
                                .min_w(0.0)
                                .truncate()
                                .a11y_hidden(),
                        ),
                );
            }
        } else if !res.body_preview.is_empty() {
            let snippet: String = res.body_preview.chars().take(360).collect();
            preview = preview
                .child(
                    el().key("github-preview-body-sep")
                        .w_full()
                        .h(1.0)
                        .fill(p.border.alpha(0.45)),
                )
                .child(
                    el().key("github-preview-body-text")
                        .w_full()
                        .px(12.0)
                        .py(10.0)
                        .child(
                            text(snippet)
                                .font(TextStyle::new(12.0, 400.0))
                                .color(p.text_dim)
                                .wrap_anywhere(),
                        ),
                );
        }
        body = body.child(preview).child(
            text_input(&state.github_modal.note_input, mono)
                .key("github-note-input")
                .label("Optional instruction")
                .single_line()
                .align_y(Align::Center)
                .w_full()
                .h(30.0)
                .px(10.0)
                .radius(radius::SM)
                .fill(p.bg_panel)
                .border(1.0, p.border.alpha(0.7))
                .color(p.text)
                .placeholder("Optional instruction for the agent…", p.text_dim)
                .on_edit(|s: &mut AppState| &mut s.github_modal.note_input),
        );
    }

    let has_result = state.github_modal.fetched.is_some();
    let footer = row()
        .key("github-modal-footer")
        .w_full()
        .px(16.0)
        .py(12.0)
        .center_y()
        .gap(8.0)
        .fill(p.bg_panel)
        .border_sides([1.0, 0.0, 0.0, 0.0], p.border.alpha(0.55))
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
                    p.green.alpha(0.14)
                } else {
                    p.bg_raised
                })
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
                    .hover(p.green.alpha(0.24))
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
        .radius(radius::LG)
        .continuous_corners()
        .clip_rounded(radius::LG)
        .fill(p.bg)
        .border(1.0, p.border)
        .child(header)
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
