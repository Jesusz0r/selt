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
    let counter_color = if subj_len > 72 { p.red } else { p.text_dim };

    let card = col()
        .key("commit-message-modal")
        .role("dialog")
        .label("Commit Message")
        .w(520.0)
        .padding(16.0)
        .gap(12.0)
        .radius(10.0)
        .fill(p.bg_panel)
        .border(1.0, p.border)
        .child(
            row()
                .w_full()
                .center_y()
                .justify_between()
                .child(
                    text(format!(
                        "Commit Message · {}",
                        state.commit_modal.source_label
                    ))
                    .font(TextStyle::new(13.5, 600.0))
                    .color(p.text),
                )
                .child(
                    text(if state.commit_modal.loading {
                        "Drafting with agent…".to_string()
                    } else {
                        format!("{subj_len}/72")
                    })
                    .font(mono)
                    .color(counter_color),
                ),
        )
        .child(
            col()
                .w_full()
                .gap(4.0)
                .child(
                    text("SUBJECT")
                        .font(TextStyle::new(10.0, 600.0))
                        .color(p.text_dim),
                )
                .child(
                    text_input(&state.commit_modal.subject_input, mono)
                        .key("commit-subject-input")
                        .label("Commit subject")
                        .single_line()
                        .align_y(Align::Center)
                        .w_full()
                        .h(28.0)
                        .px(8.0)
                        .radius(radius::SM)
                        .fill(p.bg)
                        .border(1.0, if subj_len > 72 { p.red } else { p.border })
                        .color(p.text)
                        .placeholder("feat(scope): concise summary", p.text_dim)
                        .on_edit(|s: &mut AppState| &mut s.commit_modal.subject_input),
                ),
        )
        .child(
            col()
                .w_full()
                .gap(4.0)
                .child(
                    text("BODY (OPTIONAL)")
                        .font(TextStyle::new(10.0, 600.0))
                        .color(p.text_dim),
                )
                .child(
                    text_input(&state.commit_modal.body_input, mono)
                        .key("commit-body-input")
                        .label("Commit body")
                        .w_full()
                        .h(84.0)
                        .px(8.0)
                        .py(6.0)
                        .radius(radius::SM)
                        .fill(p.bg)
                        .border(1.0, p.border)
                        .color(p.text)
                        .placeholder(
                            "Optional explanation of why this change was made…",
                            p.text_dim,
                        )
                        .on_edit(|s: &mut AppState| &mut s.commit_modal.body_input),
                ),
        )
        .child(
            row()
                .w_full()
                .center_y()
                .gap(8.0)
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
                        .border(1.0, p.border)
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
                        .border(1.0, p.border)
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
                        .border(1.0, p.accent)
                        .on_press(|s: &mut AppState| s.send_commit_modal_to_terminal())
                        .child(
                            text("Paste git commit")
                                .font(type_::LABEL)
                                .color(p.accent)
                                .a11y_hidden(),
                        ),
                ),
        );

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
