//! Editable Commit Message modal (`v0.1.80:src/components/modals.ts:showCommitMessageModal`)
//! backed by `selt-agent --complete` with deterministic heuristic fallback.

use rune::tok::{TextStyle, radius, space, type_};
use rune::{Align, Cursor, El, TextEdit, Tx, col, el, row, spacer, text, text_input};
use selt_runtime::commit_message::{
    CommitDiffFile, CommitMessageDraft, format_git_commit_command, spawn_commit_message_draft,
};

use crate::app::{ActiveModal, ActivePane, AppState};
use crate::theme::SeltPalette;

pub(crate) struct CommitModalState {
    pub(crate) loading: bool,
    pub(crate) source_label: String,
    pub(crate) subject_input: TextEdit,
    pub(crate) body_input: TextEdit,
    pub(crate) initial_subject: String,
    pub(crate) initial_body: String,
}

impl Default for CommitModalState {
    fn default() -> Self {
        Self {
            loading: false,
            source_label: String::new(),
            subject_input: TextEdit::new(""),
            body_input: TextEdit::new(""),
            initial_subject: String::new(),
            initial_body: String::new(),
        }
    }
}

impl AppState {
    pub(crate) fn open_commit_modal_for_files(
        &mut self,
        source_label: impl Into<String>,
        files: Vec<CommitDiffFile>,
    ) {
        if files.is_empty() {
            self.push_toast(
                crate::notifications::ToastTone::Warning,
                "No changed files to draft a commit message for",
            );
            return;
        }
        let immediate = selt_runtime::commit_message::suggest_commit_draft(&files);
        self.set_active_modal(ActiveModal::Commit);
        self.commit_modal.source_label = source_label.into();
        self.commit_modal.initial_subject = immediate.subject.clone();
        self.commit_modal.initial_body = immediate.body.clone();
        self.commit_modal.subject_input = TextEdit::new(&immediate.subject);
        self.commit_modal.body_input = TextEdit::new(&immediate.body);

        // In interactive runs with a waker, refine asynchronously via `selt-agent --complete`
        // if the binary exists (falls back cleanly without overwriting user edits).
        if self.bg_wake.is_some()
            && let Some(agent_bin) = crate::terminal_chooser::resolve_core_agent_bin()
        {
            self.commit_modal.loading = true;
            let cwd = self.default_terminal_cwd();
            self.commit_draft_rx = Some(spawn_commit_message_draft(
                files,
                agent_bin,
                cwd,
                self.bg_wake.clone(),
            ));
        } else {
            self.commit_modal.loading = false;
        }
    }

    pub(crate) fn apply_async_commit_draft(&mut self, draft: CommitMessageDraft) {
        self.commit_modal.loading = false;
        if self.active_modal == ActiveModal::Commit
            && self.commit_modal.subject_input.text == self.commit_modal.initial_subject
            && self.commit_modal.body_input.text == self.commit_modal.initial_body
        {
            self.commit_modal.initial_subject = draft.subject.clone();
            self.commit_modal.initial_body = draft.body.clone();
            self.commit_modal.subject_input = TextEdit::new(&draft.subject);
            self.commit_modal.body_input = TextEdit::new(&draft.body);
        }
    }

    pub(crate) fn current_commit_draft(&self) -> CommitMessageDraft {
        CommitMessageDraft {
            subject: self.commit_modal.subject_input.text.trim().to_string(),
            body: self.commit_modal.body_input.text.trim().to_string(),
        }
    }

    pub(crate) fn copy_commit_modal_message(&mut self, tx: &mut Tx) {
        let draft = self.current_commit_draft();
        if draft.subject.is_empty() {
            return;
        }
        let msg = if draft.body.is_empty() {
            draft.subject
        } else {
            format!("{}\n\n{}", draft.subject, draft.body)
        };
        tx.copy(msg);
        self.push_success_toast("Commit message copied to clipboard");
    }

    pub(crate) fn close_commit_modal(&mut self) {
        if self.active_modal == ActiveModal::Commit {
            self.active_modal = ActiveModal::None;
        }
        self.commit_modal.subject_input.focused = false;
        self.commit_modal.body_input.focused = false;
        self.commit_modal.loading = false;
        self.commit_draft_rx = None;
    }

    pub(crate) fn send_commit_modal_to_terminal(&mut self) {
        let draft = self.current_commit_draft();
        if draft.subject.is_empty() {
            return;
        }
        if self.bg_wake.is_some() && self.terminals.tabs.is_empty() {
            let cwd = self.default_terminal_cwd();
            let _ = self.terminals.spawn_shell(cwd);
        }
        if self
            .terminals
            .active_tab()
            .is_none_or(|t| t.exited_code.is_some())
        {
            self.push_toast(
                crate::notifications::ToastTone::Warning,
                "Open a live terminal to send the commit command",
            );
            return;
        }
        let cmd = format_git_commit_command(&draft);
        self.terminals.send_paste(&cmd);
        self.last_preview_draft = Some(cmd);
        self.close_commit_modal();
        self.show_terminal = true;
        self.active_pane = ActivePane::Terminal;
    }
}

pub(crate) fn commit_message_overlay(state: &AppState, p: SeltPalette) -> Option<El> {
    if state.active_modal != ActiveModal::Commit {
        return None;
    }
    let mono = TextStyle::new(11.5, 400.0).mono();
    let subj_len = state.commit_modal.subject_input.text.trim().chars().count();
    let over_limit = subj_len > 72;
    let counter_color = if over_limit { p.red } else { p.text_dim };

    let header = row()
        .key("commit-modal-header")
        .w_full()
        .h(42.0)
        .px(16.0)
        .center_y()
        .gap(10.0)
        .fill(p.bg_panel)
        .border_sides([0.0, 0.0, 1.0, 0.0], p.border.alpha(0.55))
        .child(
            row()
                .grow(1.0)
                .min_w(0.0)
                .center_y()
                .gap(6.0)
                .child(
                    text("Commit Message")
                        .font(TextStyle::new(13.0, 600.0))
                        .color(p.text)
                        .shrink_by(0.0),
                )
                .child(
                    text("·")
                        .font(TextStyle::new(12.0, 400.0))
                        .color(p.text_dim.alpha(0.55))
                        .shrink_by(0.0),
                )
                .child(
                    text(state.commit_modal.source_label.clone())
                        .font(TextStyle::new(12.0, 400.0))
                        .color(p.text_dim)
                        .min_w(0.0)
                        .truncate(),
                ),
        )
        .child(
            el().key("commit-modal-counter")
                .h(20.0)
                .px(8.0)
                .center()
                .shrink_by(0.0)
                .radius(999.0)
                .fill(if over_limit {
                    p.red.alpha(0.14)
                } else {
                    p.bg_raised
                })
                .child(
                    text(if state.commit_modal.loading {
                        "Drafting…".to_string()
                    } else {
                        format!("{subj_len}/72")
                    })
                    .font(TextStyle::new(11.0, 500.0).mono())
                    .color(if state.commit_modal.loading {
                        p.accent
                    } else {
                        counter_color
                    }),
                ),
        )
        .child(
            el().key("commit-modal-close")
                .role("button")
                .label("Close commit modal")
                .focusable(true)
                .size(24.0, 24.0)
                .shrink_by(0.0)
                .center()
                .radius(6.0)
                .cursor(Cursor::Pointer)
                .hover(p.bg_hover)
                .on_press(|s: &mut AppState| s.close_commit_modal())
                .child(
                    text("×")
                        .font(TextStyle::new(15.0, 400.0))
                        .color(p.text_dim)
                        .a11y_hidden(),
                ),
        );

    let fields = col()
        .key("commit-modal-fields")
        .w_full()
        .min_w(0.0)
        .radius(radius::MD)
        .continuous_corners()
        .clip_rounded(radius::MD)
        .fill(p.bg_panel)
        .border(1.0, p.border.alpha(0.55))
        .child(
            col()
                .key("commit-subject-group")
                .w_full()
                .px(12.0)
                .py(10.0)
                .gap(6.0)
                .child(
                    text("SUBJECT")
                        .font(TextStyle::new(10.0, 600.0))
                        .color(p.text_dim.alpha(0.7)),
                )
                .child(
                    text_input(&state.commit_modal.subject_input, mono)
                        .key("commit-subject-input")
                        .label("Commit subject")
                        .single_line()
                        .align_y(Align::Center)
                        .w_full()
                        .h(30.0)
                        .px(10.0)
                        .radius(radius::SM)
                        .fill(p.bg)
                        .border(
                            1.0,
                            if over_limit {
                                p.red
                            } else {
                                p.border.alpha(0.7)
                            },
                        )
                        .color(p.text)
                        .placeholder("feat(scope): concise summary", p.text_dim)
                        .on_edit(|s: &mut AppState| &mut s.commit_modal.subject_input),
                ),
        )
        .child(
            el().key("commit-fields-sep")
                .w_full()
                .h(1.0)
                .fill(p.border.alpha(0.45)),
        )
        .child(
            col()
                .key("commit-body-group")
                .w_full()
                .px(12.0)
                .py(10.0)
                .gap(6.0)
                .child(
                    text("BODY (OPTIONAL)")
                        .font(TextStyle::new(10.0, 600.0))
                        .color(p.text_dim.alpha(0.7)),
                )
                .child(
                    text_input(&state.commit_modal.body_input, mono)
                        .key("commit-body-input")
                        .label("Commit body")
                        .w_full()
                        .h(88.0)
                        .px(10.0)
                        .py(8.0)
                        .radius(radius::SM)
                        .fill(p.bg)
                        .border(1.0, p.border.alpha(0.7))
                        .color(p.text)
                        .placeholder(
                            "Optional explanation of why this change was made…",
                            p.text_dim,
                        )
                        .on_edit(|s: &mut AppState| &mut s.commit_modal.body_input),
                ),
        );

    let footer = row()
        .key("commit-modal-footer")
        .w_full()
        .px(16.0)
        .py(12.0)
        .center_y()
        .gap(8.0)
        .fill(p.bg_panel)
        .border_sides([1.0, 0.0, 0.0, 0.0], p.border.alpha(0.55))
        .child(spacer())
        .child(
            el().key("commit-modal-cancel")
                .role("button")
                .label("Cancel")
                .focusable(true)
                .h(28.0)
                .px(space::S3)
                .center()
                .radius(radius::SM)
                .cursor(Cursor::Pointer)
                .fill(p.bg_raised)
                .hover(p.bg_hover)
                .on_press(|s: &mut AppState| s.close_commit_modal())
                .child(
                    text("Cancel")
                        .font(type_::LABEL)
                        .color(p.text)
                        .a11y_hidden(),
                ),
        )
        .child(
            el().key("commit-modal-copy")
                .role("button")
                .label("Copy commit message")
                .focusable(true)
                .h(28.0)
                .px(space::S3)
                .center()
                .radius(radius::SM)
                .cursor(Cursor::Pointer)
                .fill(p.bg_raised)
                .hover(p.bg_hover)
                .on_press(|s: &mut AppState, tx: &mut Tx| s.copy_commit_modal_message(tx))
                .child(
                    text("Copy message")
                        .font(type_::LABEL)
                        .color(p.text)
                        .a11y_hidden(),
                ),
        )
        .child(
            el().key("commit-modal-send")
                .role("button")
                .label("Send git commit to terminal")
                .focusable(true)
                .h(28.0)
                .px(space::S3)
                .center()
                .radius(radius::SM)
                .cursor(Cursor::Pointer)
                .fill(p.accent.alpha(0.18))
                .hover(p.accent.alpha(0.28))
                .on_press(|s: &mut AppState| s.send_commit_modal_to_terminal())
                .child(
                    text("Paste git commit")
                        .font(type_::LABEL)
                        .color(p.accent)
                        .a11y_hidden(),
                ),
        );

    let card = col()
        .key("commit-message-modal")
        .role("dialog")
        .label("Commit Message")
        .w(520.0)
        .radius(radius::LG)
        .continuous_corners()
        .clip_rounded(radius::LG)
        .fill(p.bg)
        .border(1.0, p.border)
        .child(header)
        .child(
            col()
                .key("commit-modal-body")
                .w_full()
                .padding(16.0)
                .child(fields),
        )
        .child(footer);

    Some(
        el().key("commit-message-backdrop")
            .absolute(0.0, 0.0)
            .w_full()
            .h_full()
            .center()
            .fill(p.bg.alpha(0.65))
            .child(
                card.modal_tx(true, |s: &mut AppState, _| s.close_commit_modal())
                    .modal_scope("app-modal-host"),
            ),
    )
}
