//! Contextual Checks & Verify pane (`v0.1.80:src/main/checks-panel.ts` + `check-details.ts`).
//!
//! Selection never executes or cancels a check; users trigger Verify explicitly,
//! inspect exact-generation Markdown reports lazily, and send failures straight
//! back to the active terminal. Zero blocking filesystem I/O inside `view()`.

use std::sync::mpsc;

use rune::tok::{TextStyle, radius};
use rune::{
    Align, Color, Cursor, El, ScrollSpec, TextEdit, col, el, row, spacer, text, text_input,
};
use selt_runtime::cli_server::CliControlResponse;
use selt_runtime::verify::{VerifyState, detect_test_command};

use crate::app::{ActivePane, AppState, RightPane};
use crate::review_panel::{
    ButtonStyle, action_pill, empty_card, hairline_container, panel_close_btn, section_label,
};
use crate::theme::SeltPalette;

pub(crate) struct ChecksUiState {
    pub(crate) show_report: bool,
    pub(crate) editing_command: bool,
    pub(crate) output_filter_errors: bool,
    pub(crate) detected_label: Option<String>,
    pub(crate) custom_command: TextEdit,
    pub(crate) sandbox_offline: bool,
    pub(crate) pending_cli_verifies: Vec<(String, bool, mpsc::Sender<CliControlResponse>)>,
}

impl Default for ChecksUiState {
    fn default() -> Self {
        Self {
            show_report: true,
            editing_command: false,
            output_filter_errors: false,
            detected_label: None,
            custom_command: TextEdit::new(""),
            sandbox_offline: true,
            pending_cli_verifies: Vec::new(),
        }
    }
}

impl AppState {
    fn verify_root_for_active_terminal(&self) -> Option<std::path::PathBuf> {
        if let Some(tid) = self.terminals.active_tab().map(|t| t.id.as_str()) {
            let scope = self.timeline.scope_for_terminal(tid);
            if let Some(root) = self.review_root_for_scope(&scope) {
                return Some(root);
            }
        }
        self.active_root()
    }

    pub(crate) fn refresh_detected_verify_command(&mut self) {
        self.checks_ui.detected_label = self
            .verify_root_for_active_terminal()
            .and_then(|root| detect_test_command(&root))
            .map(|c| c.label);
    }

    pub(crate) fn open_checks_panel(&mut self) {
        self.refresh_detected_verify_command();
        self.set_right_pane(RightPane::Checks);
        self.terminal_fullscreen = false;
        self.active_pane = ActivePane::Editor;
    }

    pub(crate) fn close_checks_panel(&mut self) {
        self.close_right_pane_completely();
    }

    pub(crate) fn run_verify_for_active_terminal(&mut self) {
        self.refresh_detected_verify_command();
        let Some((tid, generation)) = self
            .terminals
            .active_tab()
            .map(|t| (t.id.clone(), t.generation))
        else {
            self.push_toast(
                crate::notifications::ToastTone::Warning,
                "No active terminal for Verify",
            );
            return;
        };
        let Some(root) = self.verify_root_for_active_terminal() else {
            self.push_toast(
                crate::notifications::ToastTone::Warning,
                "Open a project folder before running Verify",
            );
            return;
        };
        let custom = self.checks_ui.custom_command.text.trim().to_string();
        let custom_opt = (!custom.is_empty()).then_some(custom.as_str());
        match self.verify.start_verify(
            &tid,
            generation,
            root,
            custom_opt,
            self.checks_ui.sandbox_offline,
        ) {
            Ok(_) => {
                self.set_right_pane(RightPane::Checks);
                self.checks_ui.show_report = true;
                self.terminal_fullscreen = false;
                self.active_pane = ActivePane::Editor;
            }
            Err(err) => {
                self.set_right_pane(RightPane::Checks);
                self.terminal_fullscreen = false;
                self.active_pane = ActivePane::Editor;
                self.push_toast(crate::notifications::ToastTone::Error, err);
            }
        }
    }

    pub(crate) fn cancel_verify_for_active_terminal(&mut self) {
        if let Some(tid) = self.terminals.active_tab().map(|t| t.id.clone()) {
            self.verify.cancel_verify(&tid);
        }
    }

    pub(crate) fn send_verify_report_to_terminal(&mut self) {
        let Some((tid, generation)) = self
            .terminals
            .active_tab()
            .map(|t| (t.id.clone(), t.generation))
        else {
            return;
        };
        let Some(report) = self.verify.report_for(&tid, generation) else {
            self.push_toast(
                crate::notifications::ToastTone::Warning,
                "No check report available for this terminal",
            );
            return;
        };
        self.terminals.send_paste(&report);
        self.last_preview_draft = Some(report);
        self.active_pane = ActivePane::Terminal;
    }
}

fn state_color(state: VerifyState, p: SeltPalette) -> Color {
    match state {
        VerifyState::Pass => p.green,
        VerifyState::Fail | VerifyState::Timeout => p.red,
        VerifyState::Running => p.accent,
        VerifyState::Stale => p.yellow,
        VerifyState::Untested | VerifyState::Cancelled => p.text_dim,
    }
}

fn is_error_line(line: &str) -> bool {
    let trimmed = line.trim_start();
    let lower = trimmed.to_ascii_lowercase();
    trimmed.starts_with("error[")
        || trimmed.starts_with("error:")
        || lower.contains("failed")
        || lower.contains("panicked at")
}

fn is_ok_line(line: &str) -> bool {
    let trimmed = line.trim_end();
    trimmed.ends_with("... ok")
        || trimmed.starts_with("test result: ok")
        || trimmed.starts_with("PASS")
}

fn filter_chip(
    key: &'static str,
    label: impl Into<String>,
    count: Option<usize>,
    dot_color: Option<Color>,
    active: bool,
    p: SeltPalette,
    on_press: impl Fn(&mut AppState) + 'static,
) -> El {
    let label_str = label.into();
    let mut chip = row()
        .key(key)
        .role("button")
        .label(label_str.clone())
        .focusable(true)
        .h(24.0)
        .px(10.0)
        .w_fit()
        .shrink_by(0.0)
        .center_y()
        .gap(6.0)
        .radius(6.0)
        .cursor(Cursor::Pointer)
        .fill(if active {
            p.bg_raised
        } else {
            Color::TRANSPARENT
        })
        .hover(p.bg_hover)
        .on_press(on_press);
    if let Some(dot) = dot_color {
        chip = chip.child(el().size(6.0, 6.0).radius(3.0).fill(dot).a11y_hidden());
    }
    chip = chip.child(
        text(label_str)
            .font(TextStyle::new(12.0, 500.0))
            .color(if active { p.text } else { p.text_dim })
            .a11y_hidden(),
    );
    if let Some(n) = count {
        chip = chip.child(
            text(n.to_string())
                .font(TextStyle::new(11.0, 500.0).mono())
                .color(p.text_dim.alpha(0.65))
                .a11y_hidden(),
        );
    }
    chip
}

pub(crate) fn checks_pane(state: &AppState, p: SeltPalette) -> El {
    let mono = TextStyle::new(11.5, 400.0).mono();
    let active_tab = state.terminals.active_tab();
    let (has_tab, verify_info, report_text) = match active_tab {
        Some(tab) => {
            let info = state.verify.info_for(&tab.id);
            let raw_report = state.verify.report_for(&tab.id, tab.generation);
            (true, info, raw_report)
        }
        None => (false, Default::default(), None),
    };

    let status_col = state_color(verify_info.state, p);
    let is_running = verify_info.state == VerifyState::Running;
    let is_fail = matches!(verify_info.state, VerifyState::Fail | VerifyState::Timeout);
    let status_label = if verify_info.state == VerifyState::Untested {
        "Ready"
    } else {
        verify_info.state.label()
    };
    let detected = state
        .checks_ui
        .detected_label
        .as_deref()
        .unwrap_or("No test command detected");
    let workspace_name = state
        .active_root()
        .and_then(|r| r.file_name().map(|n| n.to_string_lossy().into_owned()))
        .unwrap_or_else(|| "this workspace".to_string());

    let is_compact = state.right_pane_tier().is_compact();
    let sandbox_label = if state.checks_ui.sandbox_offline {
        "Sandbox"
    } else {
        "Sandbox Off"
    };
    let sandbox_dot = if state.checks_ui.sandbox_offline {
        p.green
    } else {
        p.yellow
    };
    let sandbox_toggle = row()
        .key("checks-sandbox-toggle")
        .role("button")
        .label(if state.checks_ui.sandbox_offline {
            "Offline Sandbox: On"
        } else {
            "Offline Sandbox: Off"
        })
        .focusable(true)
        .h(24.0)
        .px(10.0)
        .w_fit()
        .shrink_by(0.0)
        .center_y()
        .gap(6.0)
        .radius(999.0)
        .cursor(Cursor::Pointer)
        .fill(sandbox_dot.alpha(0.12))
        .hover(p.bg_hover)
        .on_press(|s: &mut AppState| s.checks_ui.sandbox_offline = !s.checks_ui.sandbox_offline)
        .child(
            el().size(6.0, 6.0)
                .radius(3.0)
                .fill(sandbox_dot)
                .a11y_hidden(),
        )
        .child(
            text(sandbox_label)
                .font(TextStyle::new(11.5, 500.0))
                .color(sandbox_dot)
                .a11y_hidden(),
        );

    let title_group = row()
        .h(28.0)
        .min_w(0.0)
        .shrink_by(1.0)
        .center_y()
        .gap(6.0)
        .child(
            text("Checks")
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
            row()
                .key("checks-status-badge")
                .h(22.0)
                .px(8.0)
                .w_fit()
                .min_w(0.0)
                .shrink_by(1.0)
                .center_y()
                .gap(5.0)
                .radius(999.0)
                .fill(if verify_info.state == VerifyState::Untested {
                    p.bg_raised
                } else {
                    status_col.alpha(0.13)
                })
                .child(
                    el().size(6.0, 6.0)
                        .shrink_by(0.0)
                        .radius(3.0)
                        .fill(status_col),
                )
                .child(
                    text(status_label)
                        .font(TextStyle::new(11.5, 500.0))
                        .color(status_col)
                        .min_w(0.0)
                        .truncate(),
                ),
        );

    let mut header_actions = row()
        .min_w(0.0)
        .center_y()
        .gap(6.0)
        .flex_wrap()
        .child(sandbox_toggle);

    if is_running {
        header_actions = header_actions.child(action_pill(
            "checks-cancel-btn",
            "Cancel",
            ButtonStyle::Tinted(p.red),
            p,
            |s| s.cancel_verify_for_active_terminal(),
        ));
    } else {
        header_actions = header_actions.child(action_pill(
            "checks-run-btn",
            "Run Verify",
            ButtonStyle::Primary,
            p,
            |s| s.run_verify_for_active_terminal(),
        ));
    }
    let header = row()
        .key("checks-header")
        .w_full()
        .min_w(0.0)
        .min_h(42.0)
        .px(if is_compact { 10.0 } else { 14.0 })
        .py(7.0)
        .items_start()
        .gap(8.0)
        .fill(p.bg_panel)
        .border_sides([0.0, 0.0, 1.0, 0.0], p.border.alpha(0.55))
        .child(
            row()
                .grow(1.0)
                .min_w(0.0)
                .center_y()
                .justify_between()
                .gap(6.0)
                .flex_wrap()
                .child(title_group)
                .child(header_actions),
        )
        .child(el().h(28.0).center().shrink_by(0.0).child(panel_close_btn(
            "checks-back",
            "Close Checks",
            p,
            |s, tx| {
                s.close_checks_panel();
                s.focus_terminal_if_visible(tx);
            },
        )));

    let custom_trimmed = state.checks_ui.custom_command.text.trim();
    let effective_cmd = if !custom_trimmed.is_empty() {
        custom_trimmed
    } else {
        verify_info.command.as_deref().unwrap_or(detected)
    };
    let show_cmd_editor = state.checks_ui.editing_command
        || (state.checks_ui.detected_label.is_none() && custom_trimmed.is_empty());

    let mut cmd_bar = hairline_container(p).key("checks-cmd-bar");
    cmd_bar = cmd_bar.child(
        row()
            .w_full()
            .min_w(0.0)
            .px(12.0)
            .py(9.0)
            .center_y()
            .gap(10.0)
            .child(section_label("COMMAND", p).shrink_by(0.0))
            .child(
                text(effective_cmd.to_string())
                    .font(TextStyle::new(12.0, 400.0).mono())
                    .color(p.text)
                    .grow(1.0)
                    .min_w(0.0)
                    .truncate(),
            )
            .child(action_pill(
                "checks-edit-cmd-toggle",
                if show_cmd_editor {
                    "Edit ▴"
                } else {
                    "Edit ▾"
                },
                ButtonStyle::Ghost,
                p,
                |s| s.checks_ui.editing_command = !s.checks_ui.editing_command,
            )),
    );
    if let Some(reason) = &verify_info.stale_reason {
        cmd_bar = cmd_bar
            .child(
                el().key("checks-stale-div")
                    .w_full()
                    .h(1.0)
                    .fill(p.border.alpha(0.45)),
            )
            .child(
                row()
                    .key("checks-stale-notice")
                    .w_full()
                    .min_w(0.0)
                    .px(12.0)
                    .py(8.0)
                    .center_y()
                    .gap(8.0)
                    .fill(p.yellow.alpha(0.06))
                    .child(
                        el().px(6.0)
                            .py(2.0)
                            .radius(4.0)
                            .shrink_by(0.0)
                            .fill(p.yellow.alpha(0.14))
                            .child(
                                text("Stale")
                                    .font(TextStyle::new(10.5, 600.0))
                                    .color(p.yellow),
                            ),
                    )
                    .child(
                        text(reason.clone())
                            .font(TextStyle::new(12.0, 400.0))
                            .color(p.yellow)
                            .grow(1.0)
                            .min_w(0.0)
                            .wrap_anywhere(),
                    ),
            );
    }

    let mut body = col()
        .key("checks-body")
        .w_full()
        .grow(1.0)
        .min_w(0.0)
        .min_h(0.0)
        .padding(if is_compact { 10.0 } else { 16.0 })
        .gap(12.0)
        .scroll(ScrollSpec::default())
        .child(cmd_bar);

    if show_cmd_editor {
        let cmd_input = text_input(
            &state.checks_ui.custom_command,
            TextStyle::new(12.0, 400.0).mono(),
        )
        .key("checks-cmd-input")
        .label("Custom verify command")
        .single_line()
        .align_y(Align::Center)
        .min_w(0.0)
        .h(30.0)
        .px(10.0)
        .radius(6.0)
        .fill(p.bg)
        .border(1.0, p.border)
        .color(p.text)
        .placeholder(format!("Auto: {detected}"), p.text_dim)
        .on_edit(|s: &mut AppState| &mut s.checks_ui.custom_command)
        .on_submit(|s: &mut AppState, _| s.run_verify_for_active_terminal());
        let save_btn = action_pill("checks-cmd-save", "Save", ButtonStyle::Secondary, p, |s| {
            s.checks_ui.editing_command = false
        });
        let editor_inner = if is_compact {
            col()
                .w_full()
                .min_w(0.0)
                .gap(6.0)
                .child(cmd_input.w_full())
                .child(
                    row()
                        .w_full()
                        .min_w(0.0)
                        .center_y()
                        .scroll_x()
                        .scroll_x_wheel(true)
                        .child(save_btn),
                )
        } else {
            row()
                .w_full()
                .min_w(0.0)
                .center_y()
                .gap(8.0)
                .child(cmd_input.grow(1.0))
                .child(save_btn)
        };

        body = body.child(
            hairline_container(p)
                .key("checks-cmd-editor")
                .px(12.0)
                .py(10.0)
                .child(editor_inner),
        );
    }

    if let Some(content) = report_text {
        let all_lines: Vec<&str> = content.lines().take(400).collect();
        let error_count = all_lines.iter().filter(|l| is_error_line(l)).count();
        let filter_errors = state.checks_ui.output_filter_errors && error_count > 0;

        let mut output_header = row()
            .key("checks-output-header")
            .w_full()
            .min_w(0.0)
            .center_y()
            .gap(6.0)
            .flex_wrap()
            .child(section_label("OUTPUT", p).shrink_by(0.0))
            .child(spacer());

        if error_count > 0 {
            output_header = output_header
                .child(filter_chip(
                    "checks-filter-all",
                    "All",
                    None,
                    None,
                    !filter_errors,
                    p,
                    |s| s.checks_ui.output_filter_errors = false,
                ))
                .child(filter_chip(
                    "checks-filter-errors",
                    "Errors",
                    Some(error_count),
                    Some(p.red),
                    filter_errors,
                    p,
                    |s| s.checks_ui.output_filter_errors = true,
                ));
        }

        output_header = output_header.child(action_pill(
            "checks-send-btn",
            "Send to Terminal",
            if is_fail {
                ButtonStyle::Secondary
            } else {
                ButtonStyle::Ghost
            },
            p,
            |s| s.send_verify_report_to_terminal(),
        ));

        let mut report_box = hairline_container(p)
            .key("checks-report")
            .px(14.0)
            .py(12.0)
            .gap(2.0);
        for line in all_lines {
            let err = is_error_line(line);
            if filter_errors && !err {
                continue;
            }
            let line_col = if err {
                p.red
            } else if is_ok_line(line) {
                p.green
            } else {
                p.text_dim
            };
            report_box = report_box.child(
                text(line.to_string())
                    .font(mono)
                    .color(line_col)
                    .w_full()
                    .min_w(0.0)
                    .wrap_anywhere(),
            );
        }

        body = body.child(output_header).child(report_box);
    } else if has_tab {
        body = body.child(
            col()
                .key("checks-report")
                .w_full()
                .min_w(0.0)
                .px(16.0)
                .py(40.0)
                .gap(8.0)
                .center()
                .radius(radius::MD)
                .continuous_corners()
                .fill(p.bg_panel)
                .border(1.0, p.border.alpha(0.55))
                .child(
                    text(format!("Ready to verify {workspace_name}"))
                        .font(TextStyle::new(13.0, 500.0))
                        .color(p.text)
                        .max_w_full()
                        .min_w(0.0)
                        .wrap(),
                )
                .child(
                    text("Runs in an isolated offline sandbox without touching your editor state.")
                        .font(TextStyle::new(12.0, 400.0))
                        .color(p.text_dim.alpha(0.65))
                        .max_w_full()
                        .min_w(0.0)
                        .wrap(),
                )
                .child(el().pt(4.0).child(action_pill(
                    "checks-empty-run-btn",
                    "Run Verify",
                    ButtonStyle::Primary,
                    p,
                    |s| s.run_verify_for_active_terminal(),
                ))),
        );
    } else {
        body = body.child(
            empty_card(
                "No active terminal",
                "Select a terminal to run or inspect workspace checks.",
                p,
            )
            .key("checks-report"),
        );
    }

    col()
        .key("checks-pane")
        .w_full()
        .h_full()
        .min_w(0.0)
        .min_h(0.0)
        .radius(radius::LG)
        .continuous_corners()
        .clip_rounded(radius::LG)
        .fill(p.bg)
        .border(1.0, p.border)
        .child(header)
        .child(body)
}
